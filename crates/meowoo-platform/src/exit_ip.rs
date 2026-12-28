//! Exit IP discovery through Meowoo's own loopback mixed proxy (`https://1.1.1.1/cdn-cgi/trace`).
//!
//! The public IP is kept in memory only and never logged or written to disk.

use std::net::IpAddr;
use std::time::Duration;

use crate::util::ProxyRoute;

const TRACE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
const MAX_BODY_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitIpLookup {
    pub ip: String,
    pub country_code: Option<String>,
    pub location_label: Option<String>,
}

pub async fn lookup_exit_ip(mixed_port: u16) -> Option<ExitIpLookup> {
    let client = build_exit_ip_client(ProxyRoute::LoopbackMixedPort(mixed_port))?;
    fetch_exit_ip_from_url(&client, TRACE_URL).await
}

pub async fn check_site(mixed_port: u16, domain: &str) -> meowoo_model::diagnosis::SiteResult {
    use meowoo_model::diagnosis::{SiteResult, hostname};
    let Some(host) = hostname(domain) else {
        return SiteResult::Unreachable;
    };
    let Some(client) = build_exit_ip_client(ProxyRoute::LoopbackMixedPort(mixed_port)) else {
        return SiteResult::Unreachable;
    };
    match client.head(format!("https://{host}/")).send().await {
        Ok(response) => SiteResult::Http(response.status().as_u16()),
        Err(e) if e.is_timeout() => SiteResult::Timeout,
        Err(_) => SiteResult::Unreachable,
    }
}

fn build_exit_ip_client(route: ProxyRoute) -> Option<reqwest::Client> {
    route
        .client_builder()
        .ok()?
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .ok()
}

async fn fetch_exit_ip_from_url(client: &reqwest::Client, url: &str) -> Option<ExitIpLookup> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let buf = crate::util::bounded_body(resp, MAX_BODY_BYTES)
        .await
        .ok()??;
    parse_trace(&String::from_utf8_lossy(&buf))
}

#[must_use]
pub fn parse_trace(body: &str) -> Option<ExitIpLookup> {
    let field = |prefix: &'static str| {
        body.lines()
            .rev()
            .filter_map(move |line| line.strip_prefix(prefix).map(str::trim))
    };
    let ip = field("ip=")
        .find(|s| s.parse::<IpAddr>().is_ok())?
        .to_owned();
    let loc = field("loc=")
        .find(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase);
    let location_label = loc.as_deref().map(country_name_zh).map(String::from);
    Some(ExitIpLookup {
        ip,
        country_code: loc,
        location_label,
    })
}

fn country_name_zh(code: &str) -> &'static str {
    match code {
        "JP" => "日本",
        "HK" => "中国香港",
        "SG" => "新加坡",
        "US" => "美国",
        "TW" => "中国台湾",
        "GB" => "英国",
        "DE" => "德国",
        "NL" => "荷兰",
        "FR" => "法国",
        "KR" => "韩国",
        "CN" => "中国",
        _ => "海外节点",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn site_check_connects_only_to_the_provided_proxy_and_never_sends_a_url() {
        use meowoo_model::diagnosis::SiteResult;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            check_site(port, "https://example.test/key").await,
            SiteResult::Unreachable
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let len = stream.read(&mut buf).await.unwrap();
            assert!(buf[..len].starts_with(b"CONNECT example.test:443 "));
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        assert_eq!(
            check_site(port, "example.test").await,
            SiteResult::Unreachable
        );
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn trace_uses_the_last_valid_ip_and_location_independently() {
        let trace = "ip=192.0.2.1\nloc=JP\nloc= tW \r\nip= 2001:db8::7 \r\n\
                     loc=USA\nloc=é\nloc=1A\nip=192.0.2.2:80\notherip=192.0.2.3\n";
        assert_eq!(
            parse_trace(trace),
            Some(ExitIpLookup {
                ip: "2001:db8::7".into(),
                country_code: Some("TW".into()),
                location_label: Some("中国台湾".into()),
            })
        );
        assert_eq!(
            parse_trace("ip=192.0.2.4\nloc=??\n"),
            Some(ExitIpLookup {
                ip: "192.0.2.4".into(),
                country_code: None,
                location_label: None,
            })
        );
    }

    #[test]
    fn trace_localizes_known_codes_and_preserves_unknown_codes() {
        for (code, label) in [
            ("JP", "日本"),
            ("HK", "中国香港"),
            ("SG", "新加坡"),
            ("US", "美国"),
            ("TW", "中国台湾"),
            ("GB", "英国"),
            ("DE", "德国"),
            ("NL", "荷兰"),
            ("FR", "法国"),
            ("KR", "韩国"),
            ("CN", "中国"),
            ("ZZ", "海外节点"),
        ] {
            let trace = format!("ip=203.0.113.2\nloc={}\n", code.to_ascii_lowercase());
            let lookup = parse_trace(&trace).unwrap();
            assert_eq!(lookup.country_code.as_deref(), Some(code));
            assert_eq!(lookup.location_label.as_deref(), Some(label), "{code}");
        }
    }

    #[test]
    fn parses_cloudflare_trace_and_validates_ip() {
        let trace = "fl=1\nip=203.0.113.24\nloc=JP\n";
        let got = parse_trace(trace).unwrap();
        assert_eq!(got.ip, "203.0.113.24");
        assert_eq!(got.country_code.as_deref(), Some("JP"));
        assert_eq!(got.location_label.as_deref(), Some("日本"));

        assert!(parse_trace("ip=not-an-ip\nloc=JP\n").is_none());
    }

    #[tokio::test]
    async fn lookup_rejects_redirects_and_stops_streaming_past_max_body_bytes() {
        let redirect_target_hit = Arc::new(AtomicBool::new(false));
        let oversized_chunks_sent = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let hit_flag = Arc::clone(&redirect_target_hit);
        let sent_counter = Arc::clone(&oversized_chunks_sent);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hit_flag = Arc::clone(&hit_flag);
                let sent_counter = Arc::clone(&sent_counter);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut req_buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    match path {
                        "/ok" => {
                            let body = "fl=1\nip=198.51.100.7\nloc=SG\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "/redirect" => {
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/redirect-target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "/redirect-target" => {
                            hit_flag.store(true, Ordering::SeqCst);
                            let body = "ip=203.0.113.99\nloc=US\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "/oversized-stream" => {
                            let header = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            if stream.write_all(header.as_bytes()).await.is_err() {
                                return;
                            }
                            let chunk_payload = "x".repeat(1024);
                            let chunk_frame =
                                format!("{:x}\r\n{chunk_payload}\r\n", chunk_payload.len());
                            for _ in 0..256 {
                                if stream.write_all(chunk_frame.as_bytes()).await.is_err() {
                                    break;
                                }
                                let _ = stream.flush().await;
                                sent_counter.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                        _ => {}
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });

        let client = build_exit_ip_client(ProxyRoute::Direct).expect("exit ip client");

        let ok = fetch_exit_ip_from_url(&client, &format!("http://127.0.0.1:{port}/ok"))
            .await
            .expect("valid trace succeeds");
        assert_eq!(ok.ip, "198.51.100.7");
        assert_eq!(ok.country_code.as_deref(), Some("SG"));

        let redir =
            fetch_exit_ip_from_url(&client, &format!("http://127.0.0.1:{port}/redirect")).await;
        assert!(redir.is_none(), "redirects must not be followed");
        assert!(
            !redirect_target_hit.load(Ordering::SeqCst),
            "redirect target must never be requested"
        );

        let oversized = fetch_exit_ip_from_url(
            &client,
            &format!("http://127.0.0.1:{port}/oversized-stream"),
        )
        .await;
        assert!(oversized.is_none(), "oversized stream must be rejected");
        assert!(
            oversized_chunks_sent.load(Ordering::SeqCst) < 64,
            "client must abort oversized stream promptly instead of draining all 256 chunks (sent={})",
            oversized_chunks_sent.load(Ordering::SeqCst)
        );

        server.abort();
    }
}
