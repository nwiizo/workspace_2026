//! The cart, checkout, and order history.
//!
//! Checkout follows the trace of Latency 10.7.1 and waits for each step:
//! authentication (accounts), the cart and prices, the inventory check, the
//! payment, the stock write-back, the order rows, the shipment request, and
//! the delivery estimate. The inventory check reads the stock before the
//! payment and the write-back sets it to what was read minus the quantity, so
//! two purchases of the same book that overlap lose a decrement and can sell
//! more copies than exist (the anomaly serializable transactions rule out,
//! Latency 9.4.1).
//!
//! | Step | Change |
//! | --- | --- |
//! | 8 | independent calls at the same time; the stock reserved with a conditional decrement before the payment |
//! | 9 | no wait for the warehouse: the order processor asks it to ship |
//! | 10 | the delivery date predicted instead of asked for |

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::{Storefront, Upstreams};
use crate::error::ApiError;
use crate::externals::delivery_days;
use crate::features::Feature;
use crate::inventory::{NewStock, Quantity};
use crate::model::{
    Authorization, CartItem, Customer, DeliveryEstimate, NewOrder, OrderRow, Payment, Placed,
    Price, Shipment, Stock,
};

pub async fn add_to_cart(
    State(store): State<Arc<Storefront>>,
    Path(customer): Path<i64>,
    Json(item): Json<CartItem>,
) -> Result<Json<CartItem>, ApiError> {
    let path = format!("/carts/{customer}/items");
    Ok(Json(
        store.up.orders.send(Method::POST, &path, &item).await?,
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Confirmation {
    pub order_ids: Vec<i64>,
    pub total_cents: i64,
    pub ship_to: String,
    pub estimated_delivery_days: u32,
    /// Step 3: the commit position of the order (see [`Placed::lsn`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsn: Option<String>,
}

struct Line {
    item: CartItem,
    price_cents: i64,
    /// The stock read before the payment (baseline), or what was left after
    /// the reservation (step 8).
    stock_seen: i64,
}

pub async fn checkout(
    State(store): State<Arc<Storefront>>,
    Path(customer): Path<i64>,
) -> Result<Json<Confirmation>, ApiError> {
    let store = store.as_ref();
    let features = store.features;
    let parallel = features.has(Feature::Parallel);
    let reserve = features.has(Feature::ReserveStock);
    let up = &store.up;

    let account = async {
        let path = format!("/customers/{customer}");
        Ok::<Customer, ApiError>(up.accounts.get(&path).await?)
    };
    let cart = async {
        let path = format!("/carts/{customer}");
        Ok::<Vec<CartItem>, ApiError>(up.orders.get(&path).await?)
    };
    let (account, cart) = if parallel {
        tokio::try_join!(account, cart)?
    } else {
        (account.await?, cart.await?)
    };
    if cart.is_empty() {
        return Err(ApiError::EmptyCart);
    }

    let lines = if reserve {
        reserve_lines(up, &cart, parallel).await?
    } else {
        check_lines(up, &cart, parallel).await?
    };
    let total_cents = lines.iter().map(|l| l.price_cents * l.item.quantity).sum();
    if let Err(error) = pay(up, customer, total_cents).await {
        if reserve {
            let held: Vec<CartItem> = lines.iter().map(|l| l.item).collect();
            release(up, &held).await;
        }
        return Err(error);
    }
    if !reserve {
        // Write back the stock read before the payment.
        for line in &lines {
            let new = NewStock {
                stock: line.stock_seen - line.item.quantity,
            };
            let path = format!("/stock/{}", line.item.book_id);
            let _: Stock = up.inventory.send(Method::PUT, &path, &new).await?;
        }
    }
    let order = NewOrder {
        customer,
        lines: lines.iter().map(|l| l.item).collect(),
    };
    let placed: Placed = up.orders.send(Method::POST, "/orders", &order).await?;

    let ship = async {
        if !features.has(Feature::DeferShipment) {
            let shipment = Shipment {
                order_ids: placed.order_ids.clone(),
            };
            let _: bool = up
                .externals
                .send(Method::POST, "/shipments", &shipment)
                .await?;
        }
        Ok::<(), ApiError>(())
    };
    let estimate = async {
        if features.has(Feature::PredictDelivery) {
            return Ok(delivery_days(customer));
        }
        let path = format!("/delivery-estimates/{customer}");
        let estimate: DeliveryEstimate = up.externals.get(&path).await?;
        Ok::<u32, ApiError>(estimate.days)
    };
    let ((), days) = if parallel {
        tokio::try_join!(ship, estimate)?
    } else {
        (ship.await?, estimate.await?)
    };
    Ok(Json(Confirmation {
        order_ids: placed.order_ids,
        total_cents,
        ship_to: format!("{}, {}", account.name, account.address),
        estimated_delivery_days: days,
        lsn: placed.lsn,
    }))
}

async fn price(up: &Upstreams, book: i64) -> Result<Price, ApiError> {
    Ok(up.catalog.get(&format!("/books/{book}/price")).await?)
}

/// The baseline: read each line's price and stock, refusing a line whose
/// stock is short. Nothing is held, so the stock can change before the write-back.
async fn check_lines(
    up: &Upstreams,
    cart: &[CartItem],
    parallel: bool,
) -> Result<Vec<Line>, ApiError> {
    let mut lines = Vec::with_capacity(cart.len());
    for &item in cart {
        let stock = async {
            let path = format!("/stock/{}", item.book_id);
            Ok::<Stock, ApiError>(up.inventory.get(&path).await?)
        };
        let (price, stock) = if parallel {
            tokio::try_join!(price(up, item.book_id), stock)?
        } else {
            (price(up, item.book_id).await?, stock.await?)
        };
        if stock.stock < item.quantity {
            return Err(ApiError::OutOfStock(item.book_id));
        }
        lines.push(Line {
            item,
            price_cents: price.current(),
            stock_seen: stock.stock,
        });
    }
    Ok(lines)
}

/// Step 8: reserve each line's copies with a conditional decrement. If a
/// line cannot be reserved, the lines reserved before it are released.
async fn reserve_lines(
    up: &Upstreams,
    cart: &[CartItem],
    parallel: bool,
) -> Result<Vec<Line>, ApiError> {
    let mut lines: Vec<Line> = Vec::with_capacity(cart.len());
    for &item in cart {
        let reservation = async {
            let path = format!("/stock/{}/reserve", item.book_id);
            let quantity = Quantity {
                quantity: item.quantity,
            };
            Ok::<Stock, ApiError>(up.inventory.send(Method::POST, &path, &quantity).await?)
        };
        // Both run to completion, so a reservation is never abandoned mid-flight.
        let (price, reserved) = if parallel {
            tokio::join!(price(up, item.book_id), reservation)
        } else {
            (price(up, item.book_id).await, reservation.await)
        };
        let line = match (price, reserved) {
            (Ok(price), Ok(stock)) => Line {
                item,
                price_cents: price.current(),
                stock_seen: stock.stock,
            },
            (price, reserved) => {
                let mut held: Vec<CartItem> = lines.iter().map(|l| l.item).collect();
                if reserved.is_ok() {
                    held.push(item);
                }
                release(up, &held).await;
                let error = price.err().or(reserved.err());
                return Err(error.unwrap_or(ApiError::OutOfStock(item.book_id)));
            }
        };
        lines.push(line);
    }
    Ok(lines)
}

/// Gives back reserved copies. A failure is logged: the copies stay
/// reserved, which undersells but never oversells.
async fn release(up: &Upstreams, items: &[CartItem]) {
    for item in items {
        let path = format!("/stock/{}/release", item.book_id);
        let quantity = Quantity {
            quantity: item.quantity,
        };
        if let Err(error) = up
            .inventory
            .send::<_, Stock>(Method::POST, &path, &quantity)
            .await
        {
            eprintln!(
                "releasing {} of book {}: {error}",
                item.quantity, item.book_id
            );
        }
    }
}

async fn pay(up: &Upstreams, customer: i64, amount_cents: i64) -> Result<(), ApiError> {
    let payment = Payment {
        customer,
        amount_cents,
    };
    let authorization: Authorization = up
        .externals
        .send(Method::POST, "/payments", &payment)
        .await?;
    if authorization.authorized {
        Ok(())
    } else {
        Err(ApiError::Declined)
    }
}

/// The order history. In a read-only region, from step 3, a customer who has
/// checked out asks the replica for at least their last order.
pub async fn customer_orders(
    State(store): State<Arc<Storefront>>,
    Path(customer): Path<i64>,
) -> Result<Json<Vec<OrderRow>>, ApiError> {
    let mut path = format!("/customers/{customer}/orders");
    if let Some(lsn) = store.last_write(customer) {
        path.push_str(&format!("?after_lsn={lsn}"));
    }
    Ok(Json(store.up.orders.get(&path).await?))
}
