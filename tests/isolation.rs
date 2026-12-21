#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use serde_json::Value;

const BINARY: &str = env!("CARGO_BIN_EXE_plain-rss");

fn frame(source: &mut impl Read) -> Result<Vec<u8>> {
    let mut length = [0; 4];
    source.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    ensure!(length < 2 * 1024 * 1024, "unexpected worker response");
    let mut bytes = vec![0; length];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn message(source: &mut impl Read) -> Result<Value> {
    Ok(serde_json::from_slice(&frame(source)?)?)
}

fn send(pipe: &mut impl Write, request: &[u8]) -> Result<()> {
    pipe.write_all(&u32::try_from(request.len())?.to_be_bytes())?;
    pipe.write_all(request)?;
    Ok(())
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
        .env("HTTP_PROXY", "socks5://127.0.0.1:1080")
        .env("HTTPS_PROXY", "http://user:secret@proxy.invalid:99999")
        .env("NO_PROXY", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = worker.stdout.take().unwrap();
    let mut input = worker.stdin.take().unwrap();
    assert_eq!(message(&mut output)?, "Ready");

    // HTTPS-first must reject the selected proxy before looking up the feed.
    // This documentation address also fails the destination filter.
    let public = b"http://192.0.2.1/feed";
    input.write_all(&((public.len() + 1) as u32).to_be_bytes())?;
    input.write_all(&[0])?;
    input.write_all(public)?;
    assert_eq!(
        message(&mut output)?["Error"],
        "Invalid proxy configuration. Check the proxy environment variables."
    );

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
    assert_eq!(response["Feed"]["articles"][0]["title_is_preview"], true);
    ensure!(worker.wait()?.success());
    let listener = server.join().unwrap()?;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

// Exercise the actual isolated parser protocol without depending on YouTube,
// DNS, a browser or a live desktop session.
#[test]
fn isolated_youtube_parser_returns_only_validated_video_metadata() -> Result<()> {
    let mut parser = Command::new(BINARY)
        .arg("--feed-parser")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = parser.stdout.take().context("missing parser output")?;
    let mut input = parser.stdin.take().context("missing parser input")?;
    assert_eq!(message(&mut output)?, "Ready");

    let url = b"https://www.youtube.com/feeds/videos.xml?channel_id=UCabcdefghijklmnopqrstuv";
    let xml = br#"<feed xmlns="http://www.w3.org/2005/Atom"
        xmlns:yt="http://www.youtube.com/xml/schemas/2015"
        xmlns:media="http://search.yahoo.com/mrss/">
        <id>yt:channel:abcdefghijklmnopqrstuv</id><title>Example</title>
        <entry><id>yt:video:AbCdEf_12-3</id><title>New video</title>
          <published>2026-01-01T00:00:00Z</published>
          <updated>2026-01-01T00:00:00Z</updated>
          <link rel="alternate" href="https://example.org/not-a-watch-link"/>
          <media:group><media:thumbnail url="https://example.org/image"/>
            <media:description>Do not store this</media:description>
          </media:group>
        </entry>
        <entry><id>yt:video:ZbCdEf_12-3</id><title>Short</title>
          <updated>2026-01-02T00:00:00Z</updated>
          <link rel="alternate" href="https://www.youtube.com/shorts/ZbCdEf_12-3"/>
        </entry>
    </feed>"#;
    let length = u32::try_from(3 + url.len() + xml.len())?;
    input.write_all(&length.to_be_bytes())?;
    input.write_all(&[0])?;
    input.write_all(&u16::try_from(url.len())?.to_be_bytes())?;
    input.write_all(url)?;
    input.write_all(xml)?;
    drop(input);
    let response = message(&mut output)?;
    let articles = response["Feed"]["articles"]
        .as_array()
        .context("missing video articles")?;
    assert_eq!(articles.len(), 1);
    assert_eq!(articles[0]["video_id"], "AbCdEf_12-3");
    assert_eq!(articles[0]["title"], "New video");
    assert_eq!(articles[0]["date"], "2026-01-01");
    assert_eq!(articles[0]["text"], "");
    assert!(articles[0].get("link").is_none());
    ensure!(parser.wait()?.success());
    Ok(())
}

#[test]
fn offline_article_parser_handles_a_gzipped_page() -> Result<()> {
    let mut parser = Command::new(BINARY)
        .arg("--feed-parser")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = parser.stdout.take().context("missing output")?;
    let mut input = parser.stdin.take().context("missing input")?;
    assert_eq!(message(&mut output)?, "Ready");
    let url = b"https://news.example/story";
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(b"<article><p>Only the article text should survive.</p></article>")?;
    let body = encoder.finish()?;
    let len = u32::try_from(3 + url.len() + body.len())?;
    input.write_all(&len.to_be_bytes())?;
    input.write_all(&[3])?; // HTML and gzip
    input.write_all(&u16::try_from(url.len())?.to_be_bytes())?;
    input.write_all(url)?;
    input.write_all(&body)?;
    drop(input);
    let response = message(&mut output)?;
    assert_eq!(
        response["Article"]["text"],
        "Only the article text should survive."
    );
    assert_eq!(response["Article"]["truncated"], false);
    ensure!(parser.wait()?.success());
    Ok(())
}

#[test]
fn article_requests_cannot_use_feed_permissions() -> Result<()> {
    let mut worker = Command::new(BINARY)
        .arg("--fetch-supervisor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = worker.stdout.take().context("missing output")?;
    let mut input = worker.stdin.take().context("missing input")?;
    assert_eq!(message(&mut output)?, "Ready");
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let url = format!("https://{}/story", listener.local_addr()?);
    for kind in [8, 9, 12] {
        input.write_all(&u32::try_from(1 + url.len())?.to_be_bytes())?;
        input.write_all(&[kind])?;
        input.write_all(url.as_bytes())?;
        let response = message(&mut output)?;
        assert!(response["Error"].is_string());
    }
    drop(input);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    ensure!(worker.wait()?.success());
    Ok(())
}

// Hold all responses until the same server has received all 50 requests.
// This proves real overlap without relying on timings or public hosts.
#[test]
fn concurrent_feeds_obey_the_limit_and_keep_approvals_separate() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let mut supervisor = Command::new(BINARY)
        .arg("--fetch-supervisor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = supervisor.stdin.take().context("missing input")?;
    let mut output = supervisor.stdout.take().context("missing output")?;
    assert_eq!(message(&mut output)?, "Ready");

    let start = |slot: u8, approval| {
        let mut bytes = vec![16, slot, approval];
        bytes.extend_from_slice(format!("http://{address}/{slot}").as_bytes());
        bytes
    };
    send(&mut input, &start(0, 8))?;
    assert!(message(&mut output)?["Error"].is_string());
    for slot in 0..50 {
        send(&mut input, &start(slot, 1))?;
        assert_eq!(frame(&mut output)?, [u8::MAX]);
    }
    for rejected in [start(50, 1), start(0, 1), vec![2]] {
        send(&mut input, &rejected)?;
        assert!(message(&mut output)?["Error"].is_string());
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut connections = [const { None }; 50];
    for _ in 0..50 {
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(err) => return Err(err.into()),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut lines = BufReader::new((&stream).take(8192)).lines();
        let line = lines.next().context("missing request")??;
        let slot: usize = line
            .strip_prefix("GET /")
            .and_then(|path| path.split_once(' '))
            .context("missing slot")?
            .0
            .parse()?;
        for line in lines {
            if line?.is_empty() {
                break;
            }
        }
        let entry = connections.get_mut(slot).context("unknown feed")?;
        ensure!(entry.replace(stream).is_none());
    }

    for slot in (0..50).rev() {
        let mut stream = connections[slot].take().context("missing feed")?;
        let body = format!(
            "<rss version='2.0'><channel><title>Feed {slot}</title><link>http://localhost/</link><description>News</description><item><title>Item</title></item></channel></rss>"
        );
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
        drop(stream);
        send(&mut input, &[32])?;
        let bytes = frame(&mut output)?;
        let (&id, json) = bytes.split_first().context("untagged reply")?;
        let reply: Value = serde_json::from_slice(json)?;
        assert_eq!(usize::from(id), slot);
        assert_eq!(reply["Feed"]["title"], format!("Feed {slot}"), "{reply}");

        if slot == 49 {
            // Neither slot reuse nor a public HTTP exception grants local access.
            for approval in [0, 4] {
                send(&mut input, &start(49, approval))?;
                let mut reply = frame(&mut output)?;
                if reply == [u8::MAX] {
                    send(&mut input, &[32])?;
                    reply = frame(&mut output)?;
                }
                let (&id, json) = reply.split_first().context("untagged failure")?;
                assert_eq!(id, 49);
                assert_eq!(
                    serde_json::from_slice::<Value>(json)?["Error"],
                    "This local feed requires approval"
                );
            }
        }
    }
    drop(input);
    ensure!(supervisor.wait()?.success());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}
