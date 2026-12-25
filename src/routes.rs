use actix_web::web;

mod auth;
mod admin;
mod contract;
mod dashboard;
mod query;
mod health;
mod feedback;
mod dashboard_builder;
#[cfg(feature = "multichain")]
mod contract_transactions;
mod ai;
mod sql;
mod reports;
pub(crate) mod proof_reports;
mod contract_data;
mod connectors;
mod agent_payments;
pub(crate) mod openapi;
mod projects;
pub(crate) mod v1;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/api")
            .route("/openapi.json", web::get().to(openapi::serve))
            .configure(health::configure)
            .configure(connectors::configure)
            .configure(auth::configure)
            .configure(admin::configure)
            .configure(contract::configure)
            .configure(dashboard::configure)
            .configure(query::configure)
            .configure(feedback::configure)
            .configure(dashboard_builder::configure)
            .configure(ai::configure)
            .configure(sql::configure)
            .configure(reports::configure)
            .configure(projects::configure)
            .configure(v1::configure)
            .configure(agent_payments::configure)
            .configure(proof_reports::configure)
            .configure(multichain_routes)
    );
}

/// Routes that exist only in `--features multichain` builds.
fn multichain_routes(_cfg: &mut web::ServiceConfig) {
    #[cfg(feature = "multichain")]
    contract_transactions::configure(_cfg);
}
