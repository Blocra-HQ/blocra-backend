mod config;
mod db;
mod models;
mod routes;
mod handlers;
mod middleware;
mod utils;
mod errors;
mod services;
mod auth;

use actix_web::{web, App, HttpServer, middleware::Logger};
use actix_cors::Cors;
use dotenvy::dotenv;
use std::env;
#[cfg(feature = "multichain")]
use services::alchemy::AlchemyService;
use services::ai::AiService;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    dotenv().ok();
    env_logger::init();

    let config = config::Config::from_env();

    // Refuse to start without a real signing key rather than run with one
    // anyone can read in the source.
    if let Err(e) = utils::jwt::secret() {
        log::error!("❌ {e}");
        eprintln!("{e}");
        std::process::exit(1);
    }
    
    // Log configuration for debugging
    log::info!("🚀 Starting BlocRA Backend");
    log::info!("📊 Configuration:");
    // The database URL can hold credentials, so it is not logged.
    log::info!("  - Host: {}", config.host);
    log::info!("  - Port: {}", config.port);
    log::info!("  - CORS Origin: {}", config.cors_origin);
    
    // Check environment
    if env::var("RENDER").is_ok() {
        log::info!("🌐 Running on Render platform");
    }
    
    // Check /tmp directory
    if std::path::Path::new("/tmp").exists() {
        log::info!("✅ /tmp directory exists and is accessible");
    } else {
        log::error!("❌ /tmp directory does not exist!");
    }
    
    log::info!("🔌 Initializing database connection...");
    let db_pool = match db::init_pool(&config.database_url).await {
        Ok(pool) => {
            log::info!("✅ Database pool created successfully");
            pool
        }
        Err(e) => {
            log::error!("❌ Failed to create database pool: {:?}", e);
            log::error!("Database URL was: {}", config.database_url);
            panic!("Failed to create database pool: {:?}", e);
        }
    };

    // Run migrations
    log::info!("🔄 Running database migrations...");
    match db::run_migrations(&db_pool).await {
        Ok(_) => log::info!("✅ Migrations completed successfully"),
        Err(e) => {
            log::error!("❌ Failed to run migrations: {:?}", e);
            panic!("Failed to run migrations: {:?}", e);
        }
    }

    log::info!("✅ Database ready");
    
    // Optional, multichain builds only: POST /api/contract/transactions for
    // EVM chains through Alchemy.
    #[cfg(feature = "multichain")]
    let alchemy_service = {
        let service = AlchemyService::new(env::var("ALCHEMY_API_KEY").unwrap_or_default());
        if service.is_configured() {
            log::info!("✅ Alchemy service initialized");
        } else {
            log::warn!("ALCHEMY_API_KEY not set; /api/contract/transactions is disabled");
        }
        service
    };
    log::info!("  - Enabled chains: {}", services::chains::enabled_chains().join(", "));
    
    // Warn about ephemeral storage only on cloud platforms (Render, Heroku, etc.)
    if config.database_url.contains("/tmp/") && (env::var("RENDER").is_ok() || env::var("DYNO").is_ok()) {
        log::warn!("⚠️  WARNING: Using ephemeral storage (/tmp) on cloud platform");
        log::warn!("⚠️  ALL USER DATA WILL BE LOST on restart/redeploy!");
        log::warn!("⚠️  For production, use PostgreSQL or persistent disk");
        log::warn!("⚠️  See RENDER_DEPLOYMENT.md for details");
    }
    
    // Optional: the AI analyst (chat, reports, text-to-SQL). See services/ai.rs.
    let ai_service = AiService::from_env();
    if ai_service.is_configured() {
        log::info!("✅ AI analyst enabled (model {})", ai_service.model());
    } else {
        log::warn!("AI_BASE_URL not set; /api/ai/* will answer 503");
    }

    // Collected chain data for the dashboard history and SQL queries.
    let analytics_url = services::analytics::database_url(&config.database_url);
    let analytics_store = match services::analytics::Analytics::open(&analytics_url).await {
        Ok(store) => store,
        Err(e) => {
            log::error!("❌ Failed to open analytics database {analytics_url}: {e}");
            panic!("Failed to open analytics database: {e}");
        }
    };
    log::info!("✅ Analytics store at {analytics_url}");
    if services::collector::enabled() {
        services::collector::spawn(analytics_store.clone(), services::stellar::StellarService::from_env());
        services::agent_payments::spawn(analytics_store.clone());
        services::reports::warm_top_subjects(analytics_store.clone());
    } else {
        log::warn!("ANALYTICS_COLLECT=false; Stellar ledgers are not collected");
    }
    // The one-command demo's DEMO Merchant project (off unless BLOCRA_DEMO_SEED=1).
    if services::demo_seed::enabled() {
        services::demo_seed::spawn(db_pool.clone(), analytics_store.clone());
    }
    // Free Render instances sleep without visits; ping our own public URL.
    services::keep_alive::spawn();

        // Profile images are written under ./uploads; serve it even before the first upload.
    if let Err(e) = std::fs::create_dir_all("./uploads/profiles") {
        log::warn!("Could not create ./uploads: {e}");
    }

    let host = config.host.clone();
    let port = config.port;
    
    log::info!("🚀 Starting HTTP server on {}:{}", host, port);

    HttpServer::new(move || {
        // Only BlocRA's own origins (PUBLIC_URL plus CORS_ORIGIN, comma
        // separated) may call the API from a browser. There is no "*".
        let mut cors = Cors::default();
        for origin in auth::session::allowed_origins() {
            cors = cors.allowed_origin(&origin);
        }
        // Any site may GET the public API (/api/v1) with a publishable key.
        let cors = cors.allowed_origin_fn(|_, head| routes::v1::cors_allows(head));
        let cors = cors
            .allowed_methods(vec!["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"])
            .allowed_headers(vec![
                actix_web::http::header::CONTENT_TYPE,
                actix_web::http::header::AUTHORIZATION,
                actix_web::http::header::HeaderName::from_static(auth::session::CSRF_HEADER),
            ])
            .supports_credentials()
            .max_age(3600);

        // The API serves JSON only: nothing may frame it, run scripts from
        // it or sniff its types.
        let mut headers = actix_web::middleware::DefaultHeaders::new()
            .add(("X-Content-Type-Options", "nosniff"))
            .add(("X-Frame-Options", "DENY"))
            .add(("Referrer-Policy", "strict-origin-when-cross-origin"))
            .add(("Permissions-Policy", "camera=(), microphone=(), geolocation=(), payment=()"))
            .add(("Cross-Origin-Opener-Policy", "same-origin"))
            .add(("Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'; base-uri 'none'"));
        if auth::session::secure_cookies() {
            headers = headers.add(("Strict-Transport-Security", "max-age=31536000; includeSubDomains"));
        }

        let app = App::new();
        #[cfg(feature = "multichain")]
        let app = app.app_data(web::Data::new(alchemy_service.clone()));
        app
            .app_data(web::Data::new(db_pool.clone()))
            .app_data(web::Data::new(config.clone()))
            .app_data(web::Data::new(ai_service.clone()))
            .app_data(web::Data::new(analytics_store.clone()))
            // Innermost first: sessions + CSRF, then rate limits, then
            // logging and headers; CORS outermost so even 403/429 carry it.
            .wrap(auth::session::SessionMiddleware)
            .wrap(middleware::rate_limit::RateLimitMiddleware)
            .wrap(Logger::default())
            .wrap(headers)
            .wrap(cors)
            // Serve uploaded files by exact path only; no directory listing.
            .service(actix_files::Files::new("/uploads", "./uploads"))
            .configure(routes::configure)
    })
    .bind((host.as_str(), port))?
    .run()
    .await
}
