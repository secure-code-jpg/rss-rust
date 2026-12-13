mod app;
mod articles;
mod dns;
mod feed;
mod proxy;
mod render;
mod sandbox;
mod store;
mod worker;
mod xml;

const APP_ID: &str = "local.plainrss.Reader";

fn main() -> anyhow::Result<()> {
    sandbox::pin_to_one_cpu()?;
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("--feed-parser") => worker::serve_feed_parser(),
        Some("--fetch-worker") => worker::serve_worker(),
        Some("--opml-worker") => worker::serve_opml_worker(),
        Some("--worker-launcher") => worker::serve_launcher(),
        Some("--check-launcher") => sandbox::check_launcher(),
        Some("--check-supervisor") => sandbox::check_supervisor(),
        Some("--fetch-supervisor") => worker::serve_supervisor(),
        Some("--check-sandbox") => sandbox::check(),
        Some("--check-worker") => sandbox::check_worker(),
        _ => {
            // All supervisors must exist before the GUI loses process creation.
            let clients = worker::Client::start().map(|first| {
                let mut pool = vec![first];
                for _ in 1..10 {
                    let Ok(client) = worker::Client::start() else { break };
                    pool.push(client);
                }
                pool
            });
            let pids: Vec<_> = clients.iter().flatten().map(worker::Client::process_id).collect();
            sandbox::restrict_gui(&pids)?;
            app::run(clients)
        }
    }
}
