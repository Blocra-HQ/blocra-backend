use actix_web::{web, HttpResponse, Responder, ResponseError};
use crate::errors::AppError;
use crate::{handlers::dashboard as dashboard_handler, db::DbPool, services::stellar::StellarService, services::chains, services::analytics::{self, Analytics}, services::collector};
#[cfg(feature = "multichain")]
use crate::{handlers::multichain, services::chains::ChainRpc, services::starknet::StarknetRpc};
use serde::Deserialize;

#[derive(Deserialize)]
struct StatsQuery {
    chain: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct HistoryQuery {
    /// `stellar` (default); other chains only when enabled on this server.
    chain: Option<String>,
    /// How many blocks, 1 to 500 (default 60).
    limit: Option<i64>,
}

/// A stored summary younger than this is served instead of asking the RPC
/// again. Stellar ledgers close every ~5 s and the collector stores each one.
const FRESH_SECS: i64 = 8;
/// Serve stored Stellar ledgers up to this old before reading Horizon live.
const STELLAR_STALE_SECS: i64 = 60;
/// While the collector stored a ledger this recently it is working, even if
/// it is catching up; serve its newest ledger instead of a slow live read.
const COLLECTOR_ACTIVE_SECS: i64 = 45;
/// The longest a request waits on a live read before answering with the
/// newest stored block instead (a busy ledger can take Horizon a minute).
const LIVE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

pub fn configure(cfg: &mut web::ServiceConfig) {
    let scope = web::scope("/dashboards").app_data(web::Data::new(StellarService::from_env()));
    #[cfg(feature = "multichain")]
    let scope = scope.app_data(web::Data::new(StarknetRpc::new())).app_data(web::Data::new(ChainRpc::new()));
    cfg.service(
        scope
            .route("", web::get().to(get_dashboard_data))
            .route("/analytics", web::get().to(get_analytics))
            .route("/stats", web::get().to(get_blockchain_stats))
            .route("/history", web::get().to(get_history))
    );
}

async fn get_dashboard_data(pool: web::Data<DbPool>, req: actix_web::HttpRequest) -> impl Responder {
    match dashboard_handler::get_dashboard_data(&pool, &req).await {
        Ok(data) => HttpResponse::Ok().json(data),
        Err(e) => e.error_response()
    }
}

async fn get_analytics(pool: web::Data<DbPool>) -> impl Responder {
    match dashboard_handler::get_analytics(&pool).await {
        Ok(analytics) => HttpResponse::Ok().json(analytics),
        Err(e) => e.error_response()
    }
}

fn chain_not_enabled(id: &str) -> HttpResponse {
    HttpResponse::NotFound().json(serde_json::json!({
        "success": false,
        "message": format!("Chain '{id}' is not enabled here. Enabled: {}.", chains::enabled_chains().join(", "))
    }))
}

async fn get_blockchain_stats(
    req: actix_web::HttpRequest,
    stellar: web::Data<StellarService>,
    store: web::Data<Analytics>,
    query: web::Query<StatsQuery>,
) -> impl Responder {
    let chain_id = query.chain.as_deref().unwrap_or("stellar");
    if !chains::is_enabled(chain_id) {
        return chain_not_enabled(chain_id);
    }

    // Serve a block stored moments ago (by the Stellar collector or an
    // earlier request) rather than re-reading it from the RPC.
    let stored = store.latest_summary(chain_id).await.ok().flatten();
    if let Some((summary, collected_at)) = &stored {
        // The collector stores every Stellar ledger, so the store is the
        // source of truth unless it has stalled (a live Horizon read takes
        // 5-60 s). Other chains are only stored when fetched.
        let ledger_age = analytics::now() - summary["timestamp"].as_i64().unwrap_or(0);
        let fresh = if chain_id == "stellar" && collector::enabled() {
            ledger_age <= STELLAR_STALE_SECS || analytics::now() - collected_at <= COLLECTOR_ACTIVE_SECS
        } else {
            analytics::now() - collected_at <= FRESH_SECS
        };
        if fresh {
            return HttpResponse::Ok().json(summary);
        }
    }

    let live = async {
        match chain_id {
            "stellar" => dashboard_handler::get_stellar_stats(&stellar).await,
            #[cfg(feature = "multichain")]
            other => match (other, req.app_data::<web::Data<StarknetRpc>>(), req.app_data::<web::Data<ChainRpc>>()) {
                ("starknet", Some(rpc), _) => multichain::get_blockchain_stats(rpc).await,
                (_, _, Some(rpc)) => match chains::chain(other) {
                    Some(chain) => multichain::get_chain_stats(rpc, other, chain).await,
                    None => Err(AppError::NotFound(format!("Chain {other} is not enabled"))),
                },
                _ => Err(AppError::NotFound(format!("Chain {other} is not enabled"))),
            },
            #[cfg(not(feature = "multichain"))]
            _ => Err(AppError::NotFound(String::new())),
        }
    };
    #[cfg(not(feature = "multichain"))]
    if chain_id != "stellar" {
        let _ = &req;
        return chain_not_enabled(chain_id);
    }
    // A slow or failing live read falls back to the newest stored block, so
    // the dashboard always gets an answer within LIVE_READ_TIMEOUT.
    let result = match tokio::time::timeout(LIVE_READ_TIMEOUT, live).await {
        Ok(r) => r,
        Err(_) => {
            log::warn!("Live {chain_id} read took over {}s", LIVE_READ_TIMEOUT.as_secs());
            match stored {
                Some((summary, _)) => return HttpResponse::Ok().json(summary),
                None => Err(AppError::Internal(format!("{chain_id} did not answer in time"))),
            }
        }
    };
    if result.is_err() {
        if let Some((summary, _)) = stored {
            return HttpResponse::Ok().json(summary);
        }
    }
    match result {
        Ok(stats) => {
            // Every block a dashboard fetches becomes part of the history.
            if let Err(e) = store.record_summary(chain_id, &stats).await {
                log::warn!("Could not store {chain_id} block: {e}");
            }
            HttpResponse::Ok().json(stats)
        }
        Err(e) => e.error_response(),
    }
}

/// GET /api/dashboards/history?chain=&limit= : stored blocks, oldest first,
/// each in the /stats response shape.
#[utoipa::path(
    get,
    path = "/api/dashboards/history",
    tag = "network",
    params(HistoryQuery),
    responses(
        (status = 200, description = "Stored blocks (ledgers), oldest first", body = crate::routes::openapi::History),
        (status = 404, description = "The chain is not enabled on this server", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn get_history(store: web::Data<Analytics>, query: web::Query<HistoryQuery>) -> impl Responder {
    let chain_id = query.chain.as_deref().unwrap_or("stellar");
    if !chains::is_enabled(chain_id) {
        return chain_not_enabled(chain_id);
    }
    let limit = query.limit.unwrap_or(60).clamp(1, 500);
    match store.history(chain_id, limit).await.map_err(AppError::DatabaseError) {
        Ok(points) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "chain": chain_id,
            "points": points
        })),
        Err(e) => e.error_response(),
    }
}
