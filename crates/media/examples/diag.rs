use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use stream_core::providers::Lookup;
use stream_media::{
    network::{FetchRequest, HttpClient},
    prober::{ProbeLimits, StreamProber},
};
use stream_provider_sdk::http::{Header, HostError, ProviderHost, Request, Response};

struct LiveHost {
    handle: tokio::runtime::Handle,
    client: reqwest::Client,
}

impl ProviderHost for LiveHost {
    fn fetch(&self, req: Request) -> Result<Response, HostError> {
        let client = self.client.clone();
        self.handle.block_on(async move {
            let method = if req.method == "POST" {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            };
            let mut b = client.request(method, &req.url);
            if req.timeout_ms > 0 {
                b = b.timeout(Duration::from_millis(u64::from(req.timeout_ms)));
            }
            for h in req.headers {
                b = b.header(&h.name, &h.value);
            }
            if !req.body.is_empty() {
                b = b.body(req.body);
            }
            let res = b.send().await.map_err(|e| {
                eprintln!("[diag] reqwest send error for {}: {e}", req.url);
                if e.is_timeout() {
                    HostError::Timeout
                } else {
                    HostError::UpstreamFailure
                }
            })?;
            let status = res.status().as_u16();
            let headers = res
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str().ok().map(|vs| Header {
                        name: k.as_str().into(),
                        value: vs.into(),
                    })
                })
                .collect();
            let body = res
                .bytes()
                .await
                .map_err(|e| {
                    eprintln!("[diag] reqwest body error for {}: {e}", req.url);
                    HostError::UpstreamFailure
                })?
                .to_vec();
            Ok(Response {
                url: req.url,
                status,
                headers,
                body,
            })
        })
    }
    fn fetch_batch(
        &self,
        reqs: Vec<Request>,
    ) -> Result<Vec<Result<Response, HostError>>, HostError> {
        Ok(reqs.into_iter().map(|r| self.fetch(r)).collect())
    }
    fn now_unix_ms(&self) -> Result<i64, HostError> {
        Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| HostError::UpstreamFailure)?
            .as_millis() as i64)
    }
    fn random_bytes(&self, len: u32) -> Result<Vec<u8>, HostError> {
        let mut buf = vec![0u8; len as usize];
        getrandom::fill(&mut buf).map_err(|_| HostError::UpstreamFailure)?;
        Ok(buf)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let provider = args.get(1).cloned().unwrap_or_else(|| "vidapi".to_string());
    let tmdb: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1396);
    let season: i64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    let episode: i64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1);
    let media_type = args.get(5).cloned().unwrap_or_else(|| "tv".to_string());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let host = LiveHost {
        handle: tokio::runtime::Handle::current(),
        client,
    };
    let title = if media_type == "movie" {
        serde_json::json!({"type": "movie", "tmdb_id": tmdb})
    } else {
        serde_json::json!({"type": "tv", "tmdb_id": tmdb, "season": season, "episode": episode})
    };
    let lookup: Lookup = serde_json::from_value(serde_json::json!({
        "title": title,
        "device": {"formats": ["hls", "mp4"], "allow_unknown_codecs": true, "allow_unknown_resolution": true, "supports_encrypted_hls": true}
    }))?;

    let p_clone = provider.clone();
    let res = tokio::task::spawn_blocking(move || {
        stream_provider_adapters::resolve(&p_clone, &lookup, &host)
    })
    .await?;
    match res {
        Err(e) => println!("{provider} RESOLVE ERR: {e:?}"),
        Ok(r) => {
            let cands = r.candidates.unwrap_or_default();
            println!(
                "{provider} RESOLVE OK: {} cands, {} issues",
                cands.len(),
                r.issues.len()
            );
            for i in &r.issues {
                println!("  issue: {i:?}");
            }
            for c in &cands {
                println!(
                    "  cand: server={} fmt={:?} url={}",
                    c.server, c.format, c.url
                );
                println!("    ctx: {:?}", c.fetch_context);
            }
            let transport = Arc::new(HttpClient::new()?);
            if let Some(first) = cands.first() {
                let mut req = FetchRequest::get(&first.url);
                req.context = first.fetch_context.clone();
                let r = transport
                    .fetch(req, &tokio_util::sync::CancellationToken::new())
                    .await;
                match r {
                    Ok(resp) => {
                        let txt = String::from_utf8_lossy(&resp.body);
                        println!(
                            "  direct master fetch: {} len={}",
                            resp.status,
                            resp.body.len()
                        );
                        if let Some(var_line) = txt
                            .lines()
                            .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
                        {
                            let base = url::Url::parse(&first.url)?;
                            let mut var_url = base.join(var_line.trim())?;
                            if var_url.query().is_none()
                                && let Some((_, tok)) =
                                    base.query_pairs().find(|(k, _)| k == "token")
                            {
                                var_url.query_pairs_mut().append_pair("token", &tok);
                            }
                            let mut vreq = FetchRequest::get(var_url.as_str());
                            vreq.context = first.fetch_context.clone();
                            let vr = transport
                                .fetch(vreq, &tokio_util::sync::CancellationToken::new())
                                .await;
                            println!(
                                "  direct variant fetch: {:?}",
                                vr.as_ref().map(|x| (x.status, x.body.len()))
                            );
                            if let Ok(vresp) = vr {
                                let vtxt = String::from_utf8_lossy(&vresp.body);
                                let segs: Vec<String> = vtxt
                                    .lines()
                                    .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                                    .map(|s| s.trim().to_string())
                                    .collect();
                                println!(
                                    "  variant has {} segs, first={:?}",
                                    segs.len(),
                                    segs.first()
                                );
                                for idx in [0, segs.len() / 2, segs.len().saturating_sub(1)] {
                                    if let Some(seg_line) = segs.get(idx) {
                                        let mut seg_url = var_url.join(seg_line)?;
                                        if seg_url.query().is_none()
                                            && let Some((_, tok)) =
                                                var_url.query_pairs().find(|(k, _)| k == "token")
                                        {
                                            seg_url.query_pairs_mut().append_pair("token", &tok);
                                        }
                                        let mut sreq = FetchRequest::get(seg_url.as_str());
                                        sreq.context = first.fetch_context.clone();
                                        sreq.sample = true;
                                        sreq.max_response_bytes = 131072;
                                        sreq.headers
                                            .insert("Range".into(), "bytes=0-131071".into());
                                        let sr = transport
                                            .fetch(
                                                sreq,
                                                &tokio_util::sync::CancellationToken::new(),
                                            )
                                            .await;
                                        println!(
                                            "  direct seg[{idx}] fetch: {:?}",
                                            sr.as_ref().map(|x| (x.status, x.body.len()))
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => println!("  direct master fetch ERR: {e:?}"),
                }
            }
            let prober = StreamProber::new(transport, ProbeLimits::default())?;
            let probed = prober
                .probe_all(cands, &tokio_util::sync::CancellationToken::new())
                .await?;
            for p in probed {
                println!(
                    "    probe [{}]: accessible={} failure={:?} variant={:?} delivery_bps={:?}",
                    p.source.server,
                    p.observation.accessible,
                    p.observation.failure,
                    p.observation
                        .variant
                        .as_ref()
                        .map(|v| (v.width, v.height, &v.codecs)),
                    p.observation.delivery_bps
                );
            }
        }
    }
    Ok(())
}
