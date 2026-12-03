use last_seat::{Bookings, Effect, Event, Order, Status};
use rusqlite::{params, Connection, Error, Result, TransactionBehavior};
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

#[derive(Serialize, Debug)]
pub(crate) struct View {
    pub order: &'static str,
    pub seat: &'static str,
    pub status: &'static str,
    pub refund_jobs: u32,
}

pub(crate) fn initialize(path: &Path) -> Result<()> {
    let mut db = Connection::open(path)?;
    create_tables(&mut db)
}

fn create_tables(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS bookings (
             order_id INTEGER PRIMARY KEY CHECK (order_id IN (0, 1)),
             status INTEGER NOT NULL CHECK (status BETWEEN 0 AND 5)
         );
         CREATE TABLE IF NOT EXISTS refund_jobs (order_id INTEGER PRIMARY KEY REFERENCES bookings(order_id));
         INSERT OR IGNORE INTO bookings VALUES (0, 0), (1, 0);",
    )?;
    tx.commit()
}

fn read_status(db: &Connection, order: Order) -> Result<Status> {
    db.query_row(
        "SELECT status FROM bookings WHERE order_id = ?1",
        [order as u8],
        |row| {
            let value: i64 = row.get(0)?;
            match value {
                0 => Ok(Status::New),
                1 => Ok(Status::Held),
                2 => Ok(Status::Expired),
                3 => Ok(Status::Confirmed),
                4 => Ok(Status::RefundPending),
                5 => Ok(Status::Refunded),
                _ => Err(Error::IntegralValueOutOfRange(0, value)),
            }
        },
    )
}

fn view(db: &Connection, order: Order, status: Status) -> Result<View> {
    Ok(View {
        order: match order {
            Order::A => "A",
            Order::B => "B",
        },
        seat: "F-8",
        status: match status {
            Status::New => "new",
            Status::Held => "held",
            Status::Expired => "expired",
            Status::Confirmed => "confirmed",
            Status::RefundPending => "refund_pending",
            Status::Refunded => "refunded",
        },
        refund_jobs: db.query_row(
            "SELECT count(*) FROM refund_jobs WHERE order_id = ?1",
            [order as u8],
            |r| r.get(0),
        )?,
    })
}

pub(crate) fn access(path: &Path, order: Order, event: Option<Event>) -> Result<(bool, View)> {
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    access_order(&mut db, order, event)
}

fn access_order(db: &mut Connection, order: Order, event: Option<Event>) -> Result<(bool, View)> {
    let behavior = if event.is_some() {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db.transaction_with_behavior(behavior)?;
    let Some(event) = event else {
        return Ok((true, view(&tx, order, read_status(&tx, order)?)?));
    };
    let result = apply(&tx, order, event)?;
    tx.commit()?;
    Ok(result)
}

fn apply(tx: &rusqlite::Transaction<'_>, order: Order, event: Event) -> Result<(bool, View)> {
    let mut bookings = Bookings([read_status(tx, Order::A)?, read_status(tx, Order::B)?]);
    let before = bookings.status(order);
    let effect = bookings.apply(order, event);
    let after = bookings.status(order);
    if before != after {
        tx.execute(
            "UPDATE bookings SET status = ?1 WHERE order_id = ?2",
            params![after as u8, order as u8],
        )?;
    }
    if effect == Effect::QueueRefund {
        tx.execute("INSERT INTO refund_jobs VALUES (?1)", [order as u8])?;
    }
    let accepted = match event {
        Event::Hold => after == Status::Held,
        Event::Expire => before != Status::New,
        Event::Paid => after != Status::New,
        Event::RefundSettled => after == Status::Refunded,
    };
    Ok((accepted, view(tx, order, after)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_refund_insert_rolls_back_the_order_update() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        create_tables(&mut db)?;
        for (order, event) in [
            (Order::A, Event::Hold),
            (Order::A, Event::Expire),
            (Order::B, Event::Hold),
        ] {
            assert!(access_order(&mut db, order, Some(event))?.0);
        }
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_refund BEFORE INSERT ON refund_jobs
             BEGIN SELECT RAISE(ABORT, 'refund insert failed'); END;",
        )?;
        let error = access_order(&mut db, Order::A, Some(Event::Paid)).unwrap_err();
        assert_eq!(error.to_string(), "refund insert failed");
        let (_, reverted) = access_order(&mut db, Order::A, None)?;
        assert_eq!((reverted.status, reverted.refund_jobs), ("expired", 0));

        db.execute_batch("DROP TRIGGER reject_refund")?;
        for _ in 0..2 {
            let (accepted, row) = access_order(&mut db, Order::A, Some(Event::Paid))?;
            assert!(accepted);
            assert_eq!((row.status, row.refund_jobs), ("refund_pending", 1));
        }
        let (_, other) = access_order(&mut db, Order::B, None)?;
        assert_eq!((other.status, other.refund_jobs), ("held", 0));
        Ok(())
    }

    #[test]
    fn late_payment_survives_rollback_and_redelivery() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        create_tables(&mut db)?;
        for (order, event) in [
            (Order::A, Event::Hold),
            (Order::A, Event::Expire),
            (Order::B, Event::Hold),
            (Order::B, Event::Paid),
        ] {
            assert!(access_order(&mut db, order, Some(event))?.0);
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, pending) = apply(&tx, Order::A, Event::Paid)?;
        assert_eq!((pending.status, pending.refund_jobs), ("refund_pending", 1));
        tx.rollback()?;
        let (_, reverted) = access_order(&mut db, Order::A, None)?;
        assert_eq!((reverted.status, reverted.refund_jobs), ("expired", 0));
        assert_eq!(read_status(&db, Order::B)?, Status::Confirmed);
        for (event, expected) in [
            (Event::Paid, "refund_pending"),
            (Event::Paid, "refund_pending"),
            (Event::RefundSettled, "refunded"),
            (Event::Paid, "refunded"),
        ] {
            let (accepted, row) = access_order(&mut db, Order::A, Some(event))?;
            assert!(accepted);
            assert_eq!((row.order, row.status, row.refund_jobs), ("A", expected, 1));
            assert_eq!(read_status(&db, Order::B)?, Status::Confirmed);
        }
        Ok(())
    }
}
