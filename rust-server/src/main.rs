use ai_resource_center_server::{create_app, run_healthcheck_sync, AppOptions};
use std::path::PathBuf;
use tokio::net::TcpListener;

#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static INIT_MALLOC_ARENA: extern "C" fn() = init_malloc_arena;

#[cfg(target_os = "linux")]
extern "C" fn init_malloc_arena() {
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 64 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 64 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        if first == "--healthcheck" {
            let ok = run_healthcheck_sync(args.get(1).map(String::as_str));
            std::process::exit(if ok { 0 } else { 1 });
        } else if let Some(url) = first.strip_prefix("--healthcheck=") {
            let ok = run_healthcheck_sync(Some(url));
            std::process::exit(if ok { 0 } else { 1 });
        }
    }

    let dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "./data".to_string()));
    let dist_dir = std::env::var("DIST_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let allow_gateway_writes = std::env::var("GATEWAY_WRITES")
        .map(|v| v == "true")
        .unwrap_or(false);
    let worker = std::env::var("WORKER")
        .map(|v| v != "false")
        .unwrap_or(true);
    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(18323);

    let app = match create_app(AppOptions {
        dir,
        dist_dir,
        fetcher: None,
        allow_gateway_writes,
        worker,
    }) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Failed to initialize application: {e}");
            std::process::exit(1);
        }
    };

    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }

    let bind_addr = format!("{host}:{port}");
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to bind {bind_addr}: {e}");
            std::process::exit(1);
        }
    };

    let svc = axum::ServiceExt::<axum::http::Request<axum::body::Body>>::into_make_service(
        app.service.clone(),
    );

    let shutdown_signal = async {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {},
            _ = terminate => {},
        }
    };

    if let Err(e) = axum::serve(listener, svc)
        .with_graceful_shutdown(shutdown_signal)
        .await
    {
        eprintln!("Server error: {e}");
    }

    app.shutdown().await;
}
