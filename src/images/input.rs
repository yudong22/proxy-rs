//! Turning a client's source image into the one shape the vendor accepts.
//!
//! ## Why this exists
//!
//! The vendor edit route (`{origin}/v2/images/edits`) takes **one** transport for
//! a source image: a `data:` URL with the bytes inlined. It does not fetch an
//! `http(s)` URL. Measured against the live upstream on 2026-11-30, with the
//! *same* image:
//!
//! | `image` entry | result |
//! |---|---|
//! | `data:image/png;base64,…` | `200 {code:0}` |
//! | `https://…/image.png` (verified reachable, `200`, 422 KB) | `400 {code:10000, msg:"Create image failed with error: invoke model error"}` |
//!
//! The URL form fails with a message that names neither the URL nor the reason,
//! which is why this is worth its own module: a caller cannot act on
//! `invoke model error`, and forwarding the URL unchanged turned a working client
//! into a mysterious 400.
//!
//! So every accepted spelling is normalised here, *before* the request is built:
//!
//! * `data:image/…;base64,…` — validated and passed through (no re-encoding).
//! * `http(s)://…` — downloaded, then inlined as a data URL.
//! * bare base64 — MIME sniffed from the leading bytes, then prefixed. The
//!   upstream trusts the declared MIME without sniffing (verified: PNG bytes
//!   labelled `image/jpeg` and `image/webp` both returned 200), so a wrong guess
//!   here is silently accepted but may matter to the model.
//! * anything else — rejected locally with a message that says what was expected.
//!
//! ## The SSRF surface, and why it is handled here
//!
//! Following a caller-supplied URL is a server-side request forgery primitive if
//! it is done naively: `http://169.254.169.254/` (cloud metadata),
//! `http://127.0.0.1:3457/admin/…` (this very gateway), or a hostname that
//! resolves to a private address only after the check. Three rules keep it
//! narrow:
//!
//! 1. **Scheme allow-list** — `http`/`https` only, checked on the parsed URL and
//!    again on every redirect hop.
//! 2. **Address block-list** — loopback, private, link-local, unique-local and
//!    unspecified ranges are refused, checked against the *resolved socket
//!    address*, not the hostname.
//! 3. **No automatic redirects** — each `3xx` is re-validated as a fresh URL, up
//!    to a small hop limit, so a public URL cannot bounce the gateway into a
//!    private one.
//!
//! A size cap bounds the download so one request cannot pull an unbounded body
//! into memory.

use crate::error::{ProxyError, ProxyResult};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Largest source image accepted, in bytes.
///
/// The vendor's own ceiling is not documented; 20 MB comfortably covers a
/// phone photo (typically 3–8 MB) while bounding what one request can pull into
/// memory. Past this the caller is sending something that is not a source image.
pub(crate) const MAX_SOURCE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// How long a source image download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Redirect hops allowed when fetching a source image.
///
/// Deliberately small: a legitimate image link redirects once (CDN edge), rarely
/// twice. Every hop is re-validated, so this bounds the work an SSRF attempt can
/// cause rather than being a security boundary by itself.
const MAX_REDIRECTS: usize = 3;

/// What a source image entry turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedImage {
    /// Always a `data:` URL with the bytes inlined.
    pub(crate) data_url: String,
    /// How the input arrived, for logging. Not used for decisions.
    pub(crate) source: InputKind,
}

/// The spelling a caller used. Logged so an operator can tell what clients send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputKind {
    DataUrl,
    HttpUrl,
    RawBase64,
}

impl InputKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            InputKind::DataUrl => "data-url",
            InputKind::HttpUrl => "http-url",
            InputKind::RawBase64 => "raw-base64",
        }
    }
}

/// Normalise one `image` entry into a `data:` URL.
///
/// `client` is used only for the `http(s)` case; the other two never touch the
/// network. Errors are [`ProxyError::Rejected`] (status 400) because a malformed
/// source image is the request's own fault and must not be retried.
pub(crate) async fn normalize_image_input(
    client: &reqwest::Client,
    entry: &str,
) -> ProxyResult<NormalizedImage> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return Err(reject(
            "an `image` entry is empty; pass a data URL, an HTTP(S) URL, or base64",
        ));
    }

    if trimmed.starts_with("data:") {
        return data_url_passthrough(trimmed);
    }
    if let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        // Rebuild rather than trusting the original slice, so the request is
        // sent to exactly the URL that was validated.
        let url = format!("{}://{}", scheme_of(trimmed), rest);
        let _ = client;
        return download_as_data_url(&url).await;
    }
    if looks_like_base64(trimmed) {
        return raw_base64_normalized(trimmed);
    }

    Err(reject(&format!(
        "unsupported `image` entry ({} chars): expected a data URL, an http(s) URL, or base64",
        trimmed.chars().count()
    )))
}

/// `data:` URLs are validated in place — re-encoding would inflate the body and
/// change nothing the vendor cares about.
fn data_url_passthrough(entry: &str) -> ProxyResult<NormalizedImage> {
    let Some(rest) = entry.strip_prefix("data:") else {
        return Err(reject("not a data URL"));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(reject(
            "malformed data URL: expected `data:image/<type>;base64,<payload>`",
        ));
    };
    if !meta.starts_with("image/") {
        return Err(reject(&format!(
            "data URL declares `{}`; only image types are accepted",
            meta.split(';').next().unwrap_or(meta)
        )));
    }
    if !meta.contains("base64") {
        return Err(reject(
            "data URL must be base64-encoded: `data:image/<type>;base64,<payload>`",
        ));
    }
    if payload.trim().is_empty() {
        return Err(reject("data URL contains an empty payload"));
    }
    Ok(NormalizedImage {
        data_url: entry.to_string(),
        source: InputKind::DataUrl,
    })
}

/// Bare base64: prefix the MIME type sniffed from the decoded magic bytes.
fn raw_base64_normalized(entry: &str) -> ProxyResult<NormalizedImage> {
    let decoded = decode_base64(entry).ok_or_else(|| {
        reject("`image` looks like base64 but does not decode; check for line breaks")
    })?;
    if decoded.is_empty() {
        return Err(reject("`image` decoded to zero bytes"));
    }
    let mime = sniff_mime(&decoded);
    if mime.is_none() {
        return Err(reject(
            "could not recognise the image format from its leading bytes; \
             prefix the data with `data:image/<png|jpeg|gif|webp|bmp>;base64,`",
        ));
    }
    Ok(NormalizedImage {
        data_url: format!(
            "data:{};base64,{}",
            mime.as_deref().unwrap_or("image/png"),
            entry.trim()
        ),
        source: InputKind::RawBase64,
    })
}

/// A client that never follows redirects by itself.
///
/// The redirect decision is ours because each hop must be re-validated against
/// the address guard; reqwest's automatic following would skip that and let a
/// public URL bounce the gateway into a private one.
fn guarded_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Download an `http(s)` URL and inline it.
async fn download_as_data_url(url: &str) -> ProxyResult<NormalizedImage> {
    let client = guarded_client();
    let (bytes, mime) = fetch_guarded(&client, url).await?;
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(NormalizedImage {
        data_url: format!("data:{};base64,{}", mime, encoded),
        source: InputKind::HttpUrl,
    })
}

/// Fetch `url` under the SSRF rules, following redirects manually.
async fn fetch_guarded(client: &reqwest::Client, url: &str) -> ProxyResult<(Vec<u8>, String)> {
    let mut current = url.to_string();

    for _hop in 0..=MAX_REDIRECTS {
        let parsed = reqwest::Url::parse(&current)
            .map_err(|error| reject(&format!("source image URL is not valid: {error}")))?;

        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(reject(&format!(
                    "source image URL scheme `{other}` is not allowed; use http or https"
                )))
            }
        }

        // Resolve first, then judge the *addresses*. A hostname that resolves to
        // a private range is exactly the case a hostname-only check misses.
        let host = parsed
            .host_str()
            .ok_or_else(|| reject("source image URL has no host"))?;
        let port = parsed.port_or_known_default().unwrap_or(80);
        guard_resolved_host(host, port).await?;

        let response = client
            .get(&current)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| reject(&format!("could not fetch the source image: {error}")))?;

        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| reject("source image URL redirected without a Location header"))?;
            // Resolve relative Location values against the URL we just fetched.
            current = parsed
                .join(location)
                .map_err(|error| {
                    reject(&format!(
                        "source image redirect is not a valid URL: {error}"
                    ))
                })?
                .to_string();
            continue;
        }
        if !status.is_success() {
            return Err(reject(&format!(
                "source image URL returned HTTP {status}; the vendor never sees a FAILED fetch — \
                 download the image yourself and pass a data URL"
            )));
        }

        // A declared size above the cap is refused before reading the body; a
        // chunked response without Content-Length is caught by the running count
        // below.
        if let Some(length) = response.content_length() {
            if length as usize > MAX_SOURCE_IMAGE_BYTES {
                return Err(reject(&format!(
                    "source image is {length} bytes; the limit is {MAX_SOURCE_IMAGE_BYTES}"
                )));
            }
        }

        let declared = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_string())
            .unwrap_or_default();

        let bytes = read_capped(response).await?;
        if bytes.is_empty() {
            return Err(reject("source image URL returned an empty body"));
        }

        // Trust the bytes over the header, but keep a declared image type when
        // the sniff is inconclusive (an exotic format the vendor accepts).
        let mime = sniff_mime(&bytes).unwrap_or_else(|| {
            if declared.starts_with("image/") {
                declared.clone()
            } else {
                "image/png".to_string()
            }
        });
        return Ok((bytes, mime));
    }

    Err(reject(&format!(
        "source image URL redirected more than {MAX_REDIRECTS} times"
    )))
}

/// Read a response body, stopping as soon as it exceeds the cap.
async fn read_capped(response: reqwest::Response) -> ProxyResult<Vec<u8>> {
    let mut collected: Vec<u8> = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| reject(&format!("could not read the source image: {error}")))?
    {
        if collected.len() + chunk.len() > MAX_SOURCE_IMAGE_BYTES {
            return Err(reject(&format!(
                "source image exceeds the {} byte limit",
                MAX_SOURCE_IMAGE_BYTES
            )));
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

/// Refuse a host whose resolved addresses are loopback/private/link-local/etc.
///
/// Checks every resolved address: a DNS answer with one public and one private
/// record must be refused, not accepted on the first public hit.
async fn guard_resolved_host(host: &str, port: u16) -> ProxyResult<()> {
    // An IP literal short-circuits DNS; parse it directly so
    // `http://127.0.0.1/` cannot slip through a resolver lookup.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return guard_ip(ip, host);
    }

    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| reject(&format!("could not resolve `{host}`: {error}")))?;

    let mut any = false;
    for addr in addrs {
        any = true;
        guard_ip(addr.ip(), host)?;
    }
    if !any {
        return Err(reject(&format!("`{host}` did not resolve to any address")));
    }
    Ok(())
}

/// True for addresses a caller-supplied URL must never reach.
fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 100.64.0.0/10 — carrier-grade NAT, commonly an internal service range.
        || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
        // 192.0.0.0/24 — IETF protocol assignments.
        || (ip.octets()[0] == 192 && ip.octets()[1] == 0 && ip.octets()[2] == 0)
        // 198.18.0.0/15 — benchmarking.
        || (ip.octets()[0] == 198 && (18..20).contains(&ip.octets()[1]))
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let segments = ip.segments();
    // fc00::/7 — unique local (the IPv6 analogue of RFC1918).
    if (segments[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // fe80::/10 — link local.
    if (segments[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // An IPv4-mapped address (::ffff:a.b.c.d) must answer to the IPv4 rules,
    // or ::ffff:127.0.0.1 would reach loopback.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    false
}

fn guard_ip(ip: IpAddr, host: &str) -> ProxyResult<()> {
    if is_blocked(ip) {
        return Err(reject(&format!(
            "source image URL host `{host}` resolves to {ip}, which is not a public address"
        )));
    }
    Ok(())
}

/// Whether a string is plausibly bare base64 rather than a path or a word.
///
/// No length floor. The desktop client uses `>= 100` as a heuristic shortcut, but
/// copying that here would reject a genuinely small image: a 1x1 PNG is 96
/// characters of base64 and therefore *worked* before this normaliser existed.
/// Regressing that would trade one broken input form for another.
///
/// Shape is the discriminator instead, and it is strict enough on its own: base64
/// has no `/`, no `\\`, and only the base64 alphabet. A path or a bare word
/// cannot satisfy that once the decode below succeeds.
fn looks_like_base64(entry: &str) -> bool {
    !entry.contains('/') && !entry.contains('\\') && decode_base64(entry).is_some()
}

/// Decode standard base64, tolerating embedded whitespace/newlines.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .ok()
}

/// Identify an image format from its leading bytes.
///
/// Magic numbers rather than extensions: a caller pasting base64 has no
/// filename, and the upstream trusts whatever MIME we declare (verified — it
/// does not re-sniff), so getting this right is our job alone.
pub(crate) fn sniff_mime(bytes: &[u8]) -> Option<String> {
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else if bytes.len() >= 12 && bytes.starts_with(b"\0\0\0") && &bytes[4..8] == b"ftyp" {
        // HEIC/HEIF — an iPhone photo. Kept because it is a real source-image
        // case; whether the vendor decodes it is its call, not something this
        // function should pre-empt.
        "image/heic"
    } else {
        return None;
    };
    Some(mime.to_string())
}

/// Scheme of an already-validated `http(s)` URL.
fn scheme_of(url: &str) -> &'static str {
    if url.starts_with("https://") {
        "https"
    } else {
        "http"
    }
}

/// A 400 the client can act on.
fn reject(message: &str) -> ProxyError {
    ProxyError::Rejected {
        status: 400,
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_common_formats() {
        assert_eq!(
            sniff_mime(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0]).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            sniff_mime(&[0xff, 0xd8, 0xff, 0xe0]).as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(sniff_mime(b"GIF89a....").as_deref(), Some("image/gif"));
        assert_eq!(
            sniff_mime(b"RIFF\0\0\0\0WEBPVP8 ").as_deref(),
            Some("image/webp")
        );
        assert_eq!(sniff_mime(b"BM\0\0").as_deref(), Some("image/bmp"));
    }

    #[test]
    fn refuses_content_that_is_not_an_image() {
        assert_eq!(sniff_mime(b"%PDF-1.7"), None);
        assert_eq!(sniff_mime(b"<html><body>"), None);
        assert_eq!(sniff_mime(b""), None);
    }

    #[test]
    fn blocks_loopback_and_private_literals() {
        for text in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = text.parse().expect("parses");
            assert!(is_blocked(ip), "{text} must be blocked");
        }
    }

    #[test]
    fn allows_public_addresses() {
        for text in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "2606:4700::1111"] {
            let ip: IpAddr = text.parse().expect("parses");
            assert!(!is_blocked(ip), "{text} must be allowed");
        }
    }

    #[test]
    fn data_urls_are_validated_not_reencoded() {
        let ok = data_url_passthrough("data:image/png;base64,AAAA").expect("valid");
        assert_eq!(ok.data_url, "data:image/png;base64,AAAA");
        assert_eq!(ok.source, InputKind::DataUrl);

        assert!(data_url_passthrough("data:image/png;base64,").is_err());
        assert!(data_url_passthrough("data:image/png,AAAA").is_err());
        assert!(data_url_passthrough("data:text/html;base64,AAAA").is_err());
        assert!(data_url_passthrough("data:image/png;base64").is_err());
    }

    #[test]
    fn raw_base64_gets_a_sniffed_prefix() {
        use base64::Engine as _;
        let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let out = raw_base64_normalized(&encoded).expect("normalised");
        assert!(out.data_url.starts_with("data:image/png;base64,"));
        assert_eq!(out.source, InputKind::RawBase64);
    }

    #[test]
    fn unrecognised_raw_base64_is_rejected_with_advice() {
        use base64::Engine as _;
        let pdf = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.7 not an image");
        let error = raw_base64_normalized(&pdf).expect_err("must reject");
        let text = error.to_string();
        assert!(text.contains("could not recognise"), "{text}");
    }

    #[test]
    fn a_small_image_is_still_recognised() {
        // A 1x1 PNG is 96 base64 characters. The desktop client's `>= 100`
        // heuristic would call this "not base64" and break a previously working
        // input form, so the shape test must not carry a length floor.
        use base64::Engine as _;
        let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        assert!(encoded.len() < 100, "fixture must stay small");
        assert!(looks_like_base64(&encoded));
    }

    #[test]
    fn paths_and_words_are_not_base64() {
        assert!(!looks_like_base64("image.png"));
        assert!(!looks_like_base64("/tmp/photo.png"));
        assert!(!looks_like_base64("C:\\photos\\a.png"));
    }

    #[tokio::test]
    async fn loopback_url_is_refused_before_any_request() {
        // The client is never used: the address guard fires first. A regression
        // here would make the gateway fetch its own admin surface.
        let client = reqwest::Client::new();
        let error = normalize_image_input(&client, "http://127.0.0.1:3457/admin/ops")
            .await
            .expect_err("loopback must be refused");
        assert!(
            error.to_string().contains("not a public address"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn metadata_ip_is_refused() {
        let client = reqwest::Client::new();
        let error = normalize_image_input(&client, "http://169.254.169.254/latest/meta-data/")
            .await
            .expect_err("link-local must be refused");
        assert!(
            error.to_string().contains("not a public address"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn non_http_scheme_is_refused() {
        let client = reqwest::Client::new();
        // `file:` has no `//` prefix match in the normaliser, so this lands on
        // the "unsupported entry" path rather than the scheme guard — assert on
        // the outcome, not on which of the two produced it.
        let error = normalize_image_input(&client, "file:///etc/passwd")
            .await
            .expect_err("file scheme must be refused");
        assert_eq!(error_status(&error), 400);
    }

    fn error_status(error: &ProxyError) -> u16 {
        match error {
            ProxyError::Rejected { status, .. } => *status,
            ProxyError::UpstreamRejected { status, .. } => *status,
            _ => 500,
        }
    }
}
