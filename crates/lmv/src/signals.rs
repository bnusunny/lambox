//! Being stopped. SAM CLI stops a plugin with SIGTERM (`SAM_STOP_SIGNAL=sigterm`) and waits
//! for it to exit; a terminal sends Ctrl-C to the whole process group.

/// Resolves when this process receives SIGTERM. Never resolves where SIGTERM cannot be watched.
pub async fn terminate() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        term.recv().await;
        return;
    }
    std::future::pending::<()>().await
}

/// The status a process stopped by SIGTERM reports.
pub const TERMINATED: i32 = 128 + 15;
