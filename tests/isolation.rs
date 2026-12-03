use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use serde_json::Value;

const BINARY: &str = env!("CARGO_BIN_EXE_plain-rss");

fn message(source: &mut impl Read) -> Result<Value> {
    let mut length = [0; 4];
    source.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    ensure!(length < 2 * 1024 * 1024, "unexpected worker response");
    let mut bytes = vec![0; length];
    source.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[test]
fn kernel_enforces_both_sandbox_policies() -> Result<()> {
    ensure!(
        Command::new(BINARY)
            .arg("--check-sandbox")
            .status()?
            .success()
    );
    Ok(())
}

#[test]
fn isolated_import_handles_a_full_subscription_list() -> Result<()> {
    let mut supervisor = Command::new(BINARY)
        .arg("--fetch-supervisor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = supervisor.stdout.take().unwrap();
    let mut input = supervisor.stdin.take().unwrap();
    assert_eq!(message(&mut output)?, "Ready");

    let mut document = b"<?xml version='1.0' encoding='ISO-8859-1'?><opml><body>".to_vec();
    for index in 0..1_000 {
        document.extend_from_slice(b"<outline text='Caf\xe9 and local news' xmlUrl='");
        document.extend_from_slice(format!("http://localhost:9000/daily/{index}'/>").as_bytes());
    }
    document.extend_from_slice(b"</body></opml>");
    input.write_all(&((document.len() + 1) as u32).to_be_bytes())?;
    input.write_all(&[2])?;
    input.write_all(&document)?;

    let response = message(&mut output)?;
    let feeds = response["Subscriptions"]
        .as_array()
        .context("missing subscriptions")?;
    assert_eq!(feeds.len(), 1_000);
    assert_eq!(feeds[0]["title"], "Café and local news");
    assert_eq!(feeds[999]["url"], "http://localhost:9000/daily/999");
    assert!(feeds.iter().all(|feed| feed["local_access"] == false));
    drop(input);
    ensure!(supervisor.wait()?.success());
    Ok(())
}

#[test]
fn isolated_worker_fetches_a_gzip_profile_feed_and_ignores_media() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let mut worker = Command::new(BINARY)
        .arg("--fetch-supervisor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = worker.stdout.take().unwrap();
    let mut input = worker.stdin.take().unwrap();
    assert_eq!(message(&mut output)?, "Ready");

    let ipv6 = b"http://[::1]/feed";
    input.write_all(&((ipv6.len() + 1) as u32).to_be_bytes())?;
    input.write_all(&[1])?;
    input.write_all(ipv6)?;
    assert_eq!(
        message(&mut output)?["Error"],
        "IPv6 feed addresses are disabled"
    );

    let url = format!("http://localhost:{}/@Mastodon", address.port());
    let server = std::thread::spawn(move || -> Result<_> {
        listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        };
        connection.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut reader = BufReader::new(&connection);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        assert!(line.starts_with("GET /@Mastodon.rss "));
        while !line.is_empty() && line != "\r\n" {
            line.clear();
            reader.read_line(&mut line)?;
        }
        let xml = format!(
            r#"<rss version="2.0"><channel><title>Test</title><link>http://{address}/</link>
          <description>News</description><item><description><![CDATA[
          <p>Text only</p><img src="http://{address}/tracker"><video src="http://{address}/video"></video>
          <script>invisible</script>]]></description></item></channel></rss>"#
        );
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(xml.as_bytes())?;
        let payload = gzip.finish()?;
        write!(
            connection,
            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )?;
        connection.write_all(&payload)?;
        Ok(listener)
    });

    input.write_all(&((url.len() + 1) as u32).to_be_bytes())?;
    input.write_all(&[0])?;
    input.write_all(url.as_bytes())?;
    let denied = message(&mut output)?;
    assert_eq!(denied["Error"], "This local feed requires approval");

    input.write_all(&((url.len() + 1) as u32).to_be_bytes())?;
    input.write_all(&[1])?;
    input.write_all(url.as_bytes())?;
    drop(input);
    let response = message(&mut output)?;
    assert_eq!(
        response["Feed"]["articles"][0]["text"], "Text only",
        "{response}"
    );
    assert_eq!(response["Feed"]["articles"][0]["title"], "Text only");
    ensure!(worker.wait()?.success());
    let listener = server.join().unwrap()?;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}
