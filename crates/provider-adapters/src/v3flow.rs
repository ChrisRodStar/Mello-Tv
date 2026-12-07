//! Native VidFast/VidCore v3 resolve flow (vm-key-v2 + sections + workflow).
//! Shared by the `vidfast` and `vidcore` adapters; no JavaScript is executed.

use crate::{AdapterError, ProviderHost, common, destination::public_url};
use p256::{
    PublicKey, SecretKey, ecdh,
    ecdsa::{Signature, SigningKey, signature::Signer},
    elliptic_curve::sec1::ToSec1Point,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use stream_core::{
    domain::MediaType,
    providers::{
        AdapterResult, CandidateStream, FetchContext, Lookup, Metadata, PublicResourceContext,
        StreamFormat, Track,
    },
};
use stream_provider_codecs::{sha256, vidfast::v3};
use stream_provider_sdk::http::Header;

pub struct Site {
    pub origin: &'static str,
    pub provider: &'static str,
    pub namespace: &'static str,
}

#[derive(Deserialize)]
struct SourceTrack {
    #[serde(default)]
    file: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct SourceRecord {
    url: String,
    #[serde(default, rename = "tmdbId", alias = "tmdb_id", alias = "id")]
    tmdb_id: Value,
    #[serde(default)]
    mp4: Option<bool>,
    #[serde(default, rename = "noReferrer")]
    no_referrer: Option<bool>,
    #[serde(default)]
    tracks: Option<Vec<SourceTrack>>,
}

#[derive(Deserialize)]
struct ServerRecord {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: String,
}

struct Session {
    signing: SigningKey,
    signing_public: String,
    server_pub: PublicKey,
    build_id: String,
    binding: String,
    namespace: &'static str,
    origin: &'static str,
    dir: String,
    manifest: v3::Manifest,
}

fn protocol(stage: &'static str) -> AdapterError {
    AdapterError::Protocol(stage)
}

fn balanced(source: &str, start: usize, open: char, close: char) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0i32;
    for (offset, byte) in bytes.iter().enumerate().skip(start) {
        let c = *byte as char;
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(offset + 1);
            }
        }
    }
    None
}

fn split_top(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut last = 0usize;
    for (i, c) in input.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(input[last..i].trim());
                last = i + 1;
            }
            _ => {}
        }
    }
    parts.push(input[last..].trim());
    parts
}

fn table_ref(text: &str) -> Option<usize> {
    let re = Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$]*\(\)\[(\d+)\]$").ok()?;
    re.captures(text.trim())?.get(1)?.as_str().parse().ok()
}

fn trailing_ref(text: &str) -> Option<usize> {
    let re = Regex::new(r"\[(\d+)\]\s*$").ok()?;
    re.captures(text)?.get(1)?.as_str().parse().ok()
}

/// Decode the obfuscated constant table for `module`, trying both known masks.
fn decode_table(source: &str, material: &[u32; 4], module: u32) -> Option<(Vec<String>, usize)> {
    let start = source.find(&format!("{module}:"))?;
    let mut pos = start;
    while let Some(rel) = source[pos..].find("[[") {
        let begin = pos + rel;
        let end = balanced(source, begin, '[', ']')?;
        pos = end;
        if end - begin > 96 * 1024 {
            continue;
        }
        let parsed = serde_json::from_str::<Vec<Vec<f64>>>(&source[begin..end]);
        let Ok(rows) = parsed else {
            continue;
        };
        for variant in [false, true] {
            let decoded: Vec<String> = rows
                .iter()
                .enumerate()
                .map(|(r, row)| {
                    row.iter()
                        .enumerate()
                        .map(|(i, value)| {
                            let extra = if variant {
                                (13 * r + 7 * i) as u32
                            } else {
                                (r + i) as u32
                            };
                            let mask = material[(r + i) & 3].wrapping_add(extra) & 0xffff;
                            char::from_u32(((*value as i64 as u32) ^ mask) & 0xffff)
                                .unwrap_or('\u{fffd}')
                        })
                        .collect::<String>()
                })
                .collect();
            if decoded.iter().any(|line| line.contains("vm-key-v2")) {
                return Some((decoded, start));
            }
        }
    }
    None
}

struct Constants {
    binding: String,
    api_base: String,
    manifest_path: String,
    server_x: String,
    server_y: String,
}

fn read_constants(source: &str, table: &[String], table_start: usize) -> Option<Constants> {
    let mu_rel = source[table_start..].find("MU)(")?;
    let mu = table_start + mu_rel;
    let arr_start = source[mu..].find('[')? + mu;
    let arr_end = balanced(source, arr_start, '[', ']')?;
    let parts = split_top(&source[arr_start + 1..arr_end - 1]);
    let binding = table.get(table_ref(parts.first()?)?)?.clone();
    let api_base = table.get(table_ref(parts.get(4)?)?)?.clone();

    let jwk_var = parts.get(2)?.trim();
    let needle = format!("{jwk_var}=[{{");
    let def = source[..mu].rfind(&needle)?;
    let obj_start = def + needle.len() - 1;
    let obj_end = balanced(source, obj_start, '{', '}')?;
    let entries = split_top(&source[obj_start + 1..obj_end - 1]);
    let x_idx = trailing_ref(entries.get(1)?)?;
    let y_idx = trailing_ref(entries.get(2)?)?;
    let server_x = table.get(x_idx)?.clone();
    let server_y = table.get(y_idx)?.clone();

    let manifest_path = table
        .iter()
        .find(|s| s.starts_with("/_protection/") && s.ends_with("/manifest.vfm"))?
        .clone();
    if !api_base.starts_with('/') || api_base.starts_with("//") {
        return None;
    }
    Some(Constants {
        binding,
        api_base,
        manifest_path,
        server_x,
        server_y,
    })
}

fn page_chunk(source: &str, artifact: &str, chunks: &[String]) -> Option<(u32, usize)> {
    let entry_re =
        Regex::new(r":l\(\)\(\(\)=>Promise\.all\(\[([^\]]+)\]\)\.then\(t\.bind\(t,(\d+)\)\)")
            .ok()?;
    let id_re = Regex::new(r"t\.e\((\d+)\)").ok()?;
    let entry = &source[source.find(artifact)?..];
    let caps = entry_re.captures(entry)?;
    let ids: Vec<u32> = id_re
        .captures_iter(caps.get(1)?.as_str())
        .filter_map(|c| c.get(1)?.as_str().parse().ok())
        .collect();
    let module = caps.get(2)?.as_str().parse().ok()?;
    let last = *ids.last()?;
    let find = |list: &[String]| -> Option<usize> {
        list.iter().position(|url| {
            Regex::new(r"/(\d+)\.[a-f0-9]+\.js$")
                .ok()
                .and_then(|re| re.captures(url))
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u32>().ok())
                == Some(last)
        })
    };
    Some((module, find(chunks)?))
}

fn random_secret(host: &dyn ProviderHost) -> Result<SecretKey, AdapterError> {
    for _ in 0..16 {
        let bytes = host.random_bytes(32)?;
        if let Ok(key) = SecretKey::from_slice(&bytes) {
            return Ok(key);
        }
    }
    Err(protocol("VidFast ECDH key"))
}

fn b64(bytes: &[u8]) -> String {
    v3::b64u_encode(bytes)
}

impl Session {
    fn post(
        &self,
        host: &dyn ProviderHost,
        api_base: &str,
        action: &str,
        kind: &str,
        extra: Map<String, Value>,
        token: &str,
    ) -> Result<Vec<u8>, AdapterError> {
        let secret = random_secret(host)?;
        let client_public = b64(secret.public_key().to_sec1_point(false).as_bytes());
        let shared = ecdh::diffie_hellman(secret.to_nonzero_scalar(), self.server_pub.as_affine());

        let mut base = Map::new();
        base.insert("clientPublic".into(), Value::String(client_public));
        for (key, value) in extra {
            base.insert(key, value);
        }
        base.insert("nonce".into(), Value::String(b64(&host.random_bytes(16)?)));
        base.insert(
            "requestId".into(),
            Value::String(b64(&host.random_bytes(16)?)),
        );
        base.insert(
            "signingPublic".into(),
            Value::String(self.signing_public.clone()),
        );
        base.insert("token".into(), Value::String(token.to_string()));

        let canonical = v3::canon_json(&Value::Object(base.clone()))
            .map_err(|_| protocol("VidFast signing"))?;
        let signature: Signature = self.signing.sign(&canonical);
        base.insert("proof".into(), Value::String(b64(&signature.to_bytes())));
        let body =
            v3::canon_json(&Value::Object(base)).map_err(|_| protocol("VidFast request body"))?;
        let digest = sha256(&[&body]);

        let mut request = common::post(
            format!("{}{api_base}/{action}", self.origin),
            &format!("{}/", self.origin),
            512 * 1024,
        );
        request.timeout_ms = 5_000;
        request.headers.push(Header {
            name: "Content-Type".into(),
            value: "application/json".into(),
        });
        request.headers.push(Header {
            name: "Origin".into(),
            value: self.origin.into(),
        });
        request.body = body;
        let response = common::fetch(host, request)?;

        let envelope: Value = serde_json::from_slice(&response.body)
            .map_err(|_| protocol("VidFast response envelope"))?;
        let envelope_header = envelope
            .get("header")
            .ok_or_else(|| protocol("VidFast envelope header"))?;
        let cipher = envelope
            .get("cipher")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol("VidFast envelope cipher"))?;
        v3::decrypt_envelope(
            &shared,
            &self.build_id,
            &self.binding,
            v3::Envelope {
                kind,
                digest: &digest,
                header: envelope_header,
                cipher,
            },
            self.namespace,
        )
        .map_err(|_| protocol("VidFast envelope decrypt"))
    }

    fn region_sections(
        &self,
        host: &dyn ProviderHost,
        api_base: &str,
        region: u8,
        token: &str,
    ) -> Result<BTreeMap<u8, Vec<u8>>, AdapterError> {
        let keys = self.post(
            host,
            api_base,
            "vm-key-v2",
            "vm-key",
            vm_key_extra(region, &self.manifest),
            token,
        )?;
        let parsed: v3::VmKeyResponse =
            serde_json::from_slice(&keys).map_err(|_| protocol("VidFast vm-key record"))?;
        let mut map = BTreeMap::new();
        for entry in parsed.keys {
            if let Ok(key) = v3::b64_any(&entry.key) {
                map.insert(entry.id, key);
            }
        }

        let mut out = BTreeMap::new();
        for section in self.manifest.sections.iter().filter(|s| s.region == region) {
            let Some(key) = map.get(&section.id) else {
                continue;
            };
            let url = format!("{}{}section-{:08x}.vfs", self.origin, self.dir, section.id);
            let mut request = common::get(url, &format!("{}/", self.origin), 512 * 1024);
            request.timeout_ms = 5_000;
            let response = common::fetch(host, request)?;
            if let Ok(plain) = v3::decrypt_section(key, &response.body, self.namespace) {
                out.insert(section.kind, plain);
            }
        }
        Ok(out)
    }
}

fn vm_key_extra(region: u8, manifest: &v3::Manifest) -> Map<String, Value> {
    let mut extra = Map::new();
    extra.insert("entrypoint".into(), json!(region));
    extra.insert("manifest".into(), Value::String(manifest.hash_hex.clone()));
    extra.insert(
        "packageId".into(),
        Value::String(manifest.package_id.clone()),
    );
    extra
}

fn section_action(sections: &BTreeMap<u8, Vec<u8>>) -> Result<String, AdapterError> {
    let payload = sections
        .get(&2)
        .ok_or_else(|| protocol("VidFast VMC3 section"))?;
    let table = v3::parse_vmc3(payload).map_err(|_| protocol("VidFast VMC3 parse"))?;
    v3::pick_action(&table.values).map_err(|_| protocol("VidFast workflow action"))
}

pub fn resolve(
    site: &Site,
    lookup: &Lookup,
    path: &str,
    host: &dyn ProviderHost,
) -> Result<AdapterResult, AdapterError> {
    let page_url = format!("{}{path}", site.origin);
    let mut page_req = common::get(&page_url, &format!("{}/", site.origin), 2 * 1024 * 1024);
    page_req.timeout_ms = 6_000;
    let page = common::fetch(host, page_req)?;
    let html = std::str::from_utf8(&page.body)
        .map_err(|_| protocol("VidFast page encoding"))?
        .to_string();

    let artifact = Regex::new(r#"\\"artifact\\":\\"([^"\\]+)\\""#)
        .ok()
        .and_then(|re| re.captures(&html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| protocol("VidFast artifact"))?;
    let page_token = Regex::new(r#"\\"en\\":\\"([^"\\]+)\\""#)
        .ok()
        .and_then(|re| re.captures(&html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| protocol("VidFast page token"))?;
    let material: [u32; 4] = Regex::new(r#"\\"material\\":\[([0-9,]+)\]"#)
        .ok()
        .and_then(|re| re.captures(&html))
        .and_then(|c| {
            let mut words = c.get(1)?.as_str().split(',');
            Some([
                words.next()?.parse().ok()?,
                words.next()?.parse().ok()?,
                words.next()?.parse().ok()?,
                words.next()?.parse().ok()?,
            ])
        })
        .ok_or_else(|| protocol("VidFast material"))?;

    let chunk_re =
        Regex::new(r#"/_next/static/chunks/[^\\"]+\.js"#).map_err(|_| protocol("regex"))?;
    let mut seen = BTreeSet::new();
    let chunks: Vec<String> = chunk_re
        .find_iter(&html)
        .map(|m| m.as_str().to_string())
        .filter(|c| seen.insert(c.clone()))
        .collect();

    // Locate player chunk via the page chunk entry table.
    let mut ordered: Vec<String> = chunks
        .iter()
        .filter(|c| c.contains("/app/") && c.contains("page-"))
        .cloned()
        .collect();
    ordered.extend(chunks.iter().filter(|c| c.contains("page-")).cloned());
    ordered.extend(chunks.iter().cloned());
    ordered.dedup();

    let mut player: Option<(u32, String)> = None;
    for chunk in &ordered {
        let mut req = common::get(
            format!("{}{chunk}", site.origin),
            &format!("{}/", site.origin),
            3 * 1024 * 1024,
        );
        req.timeout_ms = 4_000;
        let Ok(resp) = common::fetch(host, req) else {
            continue;
        };
        let Ok(source) = std::str::from_utf8(&resp.body) else {
            continue;
        };
        if let Some((module, index)) = page_chunk(source, &artifact, &chunks) {
            player = Some((module, chunks[index].clone()));
            break;
        }
    }
    let (module, player_path) = player.ok_or_else(|| protocol("VidFast player chunk"))?;

    let mut player_req = common::get(
        format!("{}{player_path}", site.origin),
        &format!("{}/", site.origin),
        4 * 1024 * 1024,
    );
    player_req.timeout_ms = 6_000;
    let player_body = common::fetch(host, player_req)?;
    let player_source =
        std::str::from_utf8(&player_body.body).map_err(|_| protocol("VidFast player encoding"))?;
    let (table, table_start) = decode_table(player_source, &material, module)
        .ok_or_else(|| protocol("VidFast constant table"))?;
    let constants = read_constants(player_source, &table, table_start)
        .ok_or_else(|| protocol("VidFast constants"))?;

    let manifest_url = format!("{}{}", site.origin, constants.manifest_path);
    let mut manifest_req = common::get(&manifest_url, &format!("{}/", site.origin), 256 * 1024);
    manifest_req.timeout_ms = 5_000;
    let manifest_bytes = common::fetch(host, manifest_req)?.body;
    let manifest = v3::parse_manifest(&manifest_bytes).map_err(|_| protocol("VidFast manifest"))?;
    let dir = match constants.manifest_path.rfind('/') {
        Some(index) => constants.manifest_path[..=index].to_string(),
        None => return Err(protocol("VidFast manifest dir")),
    };

    let signing = SigningKey::from_slice(&random_secret(host)?.to_bytes())
        .map_err(|_| protocol("VidFast signing key"))?;
    let signing_public = b64(signing.verifying_key().to_sec1_point(false).as_bytes());
    let server_pub = v3::server_public_key(&constants.server_x, &constants.server_y)
        .map_err(|_| protocol("VidFast server key"))?;
    let session = Session {
        signing,
        signing_public,
        server_pub,
        build_id: manifest.build_id.clone(),
        binding: constants.binding.clone(),
        namespace: site.namespace,
        origin: site.origin,
        dir,
        manifest,
    };

    let region1 = session.region_sections(host, &constants.api_base, 1, &page_token)?;
    let servers_action = section_action(&region1)?;
    let servers_body = session.post(
        host,
        &constants.api_base,
        &servers_action,
        "servers",
        Map::new(),
        &page_token,
    )?;
    let servers: Vec<ServerRecord> =
        serde_json::from_slice(&servers_body).map_err(|_| protocol("VidFast servers record"))?;
    let server = servers
        .into_iter()
        .find(|s| !s.data.is_empty())
        .ok_or(AdapterError::Unavailable("VidFast servers"))?;

    let region2 = session.region_sections(host, &constants.api_base, 2, &server.data)?;
    let fetch_action = section_action(&region2)?;

    let mut record: Option<SourceRecord> = None;
    for _ in 0..3 {
        if let Ok(body) = session.post(
            host,
            &constants.api_base,
            &fetch_action,
            "fetch",
            Map::new(),
            &server.data,
        ) && let Ok(parsed) = serde_json::from_slice::<SourceRecord>(&body)
        {
            record = Some(parsed);
            break;
        }
    }
    let record = record.ok_or_else(|| protocol("VidFast fetch record"))?;

    build_candidates(site, lookup, record, server.name)
}

fn build_candidates(
    site: &Site,
    lookup: &Lookup,
    record: SourceRecord,
    server_name: String,
) -> Result<AdapterResult, AdapterError> {
    let mut issues = Vec::new();
    if record.url.is_empty() || public_url(&record.url).is_err() {
        return Err(AdapterError::Unavailable("VidFast source"));
    }
    let tmdb_matches = match &record.tmdb_id {
        Value::Number(n) => n.as_i64() == Some(lookup.title.tmdb_id.get()),
        Value::String(s) => s.trim().parse::<i64>().ok() == Some(lookup.title.tmdb_id.get()),
        Value::Null => true,
        _ => false,
    };
    if !tmdb_matches {
        issues.push(common::issue(
            &AdapterError::Protocol("VidFast tmdb mismatch"),
            "sources",
        ));
    }

    let mut format = if record.url.ends_with(".m3u8") {
        StreamFormat::Hls
    } else if record.url.ends_with(".mp4") {
        StreamFormat::Mp4
    } else if record.url.ends_with(".mpd") {
        StreamFormat::Dash
    } else {
        StreamFormat::Hls
    };
    if record.mp4 == Some(true) {
        format = StreamFormat::Mp4;
    }

    let no_ref = record.no_referrer == Some(true);
    let public_resources = if no_ref {
        None
    } else {
        Some(PublicResourceContext {
            origin: site.origin.into(),
            referer: format!("{}/", site.origin),
        })
    };

    let mut tracks = Vec::new();
    if let Some(source_tracks) = record.tracks {
        for track in source_tracks {
            if track.file.is_empty() || public_url(&track.file).is_err() {
                continue;
            }
            tracks.push(Track {
                kind: "subtitles".into(),
                language: track.label.clone(),
                name: track.label,
                url: track.file,
                ..Default::default()
            });
        }
    }
    let tracks_known = !tracks.is_empty();

    let provider = common::provider_id(site.provider)?;
    let id = common::hash_id(&[server_name.as_bytes(), b"\x00", record.url.as_bytes()]);
    let media_type_ok =
        lookup.title.media_type == MediaType::Movie || lookup.title.media_type == MediaType::Tv;
    if !media_type_ok {
        return Err(AdapterError::Input);
    }

    let candidate = CandidateStream {
        expires_at: None,
        id,
        server: if server_name.is_empty() {
            site.provider.to_string()
        } else {
            server_name
        },
        selected_variant_url: String::new(),
        url: record.url,
        provider,
        format,
        title: lookup.title.clone(),
        fetch_context: FetchContext {
            scopes: Vec::new(),
            public_resources,
        },
        resolver_metadata: Metadata {
            tracks,
            tracks_known,
            ..Default::default()
        },
        content_verified: false,
    };
    Ok(common::result(vec![candidate], issues))
}
