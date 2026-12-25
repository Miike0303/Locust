use anyhow::Context;

pub(crate) async fn cmd_server(port: u16) -> anyhow::Result<()> {
    let state = locust_server::create_app_state()?;
    println!(
        "Starting Project Locust server on http://localhost:{}",
        port
    );
    println!("Press Ctrl+C to stop");
    tokio::select! {
        result = locust_server::start_server(state.clone(), port) => result.with_context(|| {
            format!(
                "Cannot start server on 127.0.0.1:{port}. Check loopback/socket permissions or choose another --port."
            )
        }),
        Ok(()) = tokio::signal::ctrl_c() => {
            state.db.close(std::time::Duration::from_secs(3));
            // Running work ends here; to return would wait for it.
            std::process::exit(0);
        }
    }
}
