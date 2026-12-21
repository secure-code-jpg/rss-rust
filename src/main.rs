#![deny(unsafe_code)]

mod app;
mod articles;
mod dns;
mod feed;
mod fonts;
mod proxy;
mod render;
// Linux syscall wrappers and the pre-exec hook live only in this module.
#[allow(unsafe_code)]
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
            let client = worker::Client::start();
            sandbox::restrict_gui(client.as_ref().ok().map(worker::Client::process_id))?;
            app::run(client)
        }
    }
}
