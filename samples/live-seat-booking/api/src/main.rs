mod store;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use last_seat::{Event, Order};
use std::path::PathBuf;

async fn order_response(db: PathBuf, id: String, event: Option<Event>) -> Response {
    let order = match id.as_str() {
        "A" => Order::A,
        "B" => Order::B,
        _ => return (StatusCode::NOT_FOUND, "unknown order").into_response(),
    };
    match tokio::task::spawn_blocking(move || store::access(&db, order, event)).await {
        Ok(Ok((accepted, view))) => {
            let code = if accepted {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            };
            (code, Json(view)).into_response()
        }
        Ok(Err(error)) => {
            eprintln!("booking database: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("booking task: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn get_order(State(db): State<PathBuf>, Path(id): Path<String>) -> Response {
    order_response(db, id, None).await
}

async fn post_event(
    State(db): State<PathBuf>,
    Path((id, event)): Path<(String, String)>,
) -> Response {
    let event = match event.as_str() {
        "hold" => Event::Hold,
        "expire" => Event::Expire,
        "paid" => Event::Paid,
        "refund-settled" => Event::RefundSettled,
        _ => return (StatusCode::NOT_FOUND, "unknown event").into_response(),
    };
    order_response(db, id, Some(event)).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = std::env::var_os("BOOKING_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| "last-seat.sqlite3".into());
    store::initialize(&db)?;
    let port = std::env::var("BOOKING_PORT").unwrap_or_else(|_| "3000".to_owned());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>()?)).await?;
    println!("http://{}", listener.local_addr()?);
    let app = Router::new()
        .route("/orders/{id}", get(get_order))
        .route("/orders/{id}/events/{event}", post(post_event))
        .with_state(db);
    axum::serve(listener, app).await?;
    Ok(())
}
