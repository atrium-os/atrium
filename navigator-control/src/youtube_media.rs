//! The current embed may use the delivery URL issued by its successful player reply.
//! Preserve the signed query. The provider script fills in its transport counters.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub const MIME: &str = "application/vnd.yt-ump";
pub const BODY: usize = 8192;
pub const REPLY: usize = 2 * 1024 * 1024;
pub const REQUESTS: usize = 12;
// The full-clip fixture uses one destination and bounded windows. Bootstrap
// bytes are accounted separately and never replenished by media progress.
const WINDOWS: usize = 128;
pub const MAX_REQUESTS: usize = WINDOWS * REQUESTS;
pub const SESSION_BYTES: usize = 128 * 1024 * 1024;
const WINDOW_BYTES: usize = 8 * 1024 * 1024;
pub const LIFETIME: Duration = Duration::from_secs(3600);

pub struct DeliveryBudget {
    started: Instant,
    window: Instant,
    windows: usize,
    requests: usize,
    bytes: usize,
    total: usize,
}

pub fn budget_needs_renewal(requests: usize, bytes: usize, elapsed: Duration) -> bool {
    requests >= REQUESTS
        || WINDOW_BYTES.saturating_sub(bytes) < REPLY
        || elapsed >= crate::youtube::PLAYER_WINDOW
}

impl DeliveryBudget {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            window: now,
            windows: 1,
            requests: 0,
            bytes: 0,
            total: 0,
        }
    }

    pub fn needs_renewal(&self, now: Instant) -> bool {
        budget_needs_renewal(self.requests, self.bytes, now.duration_since(self.window))
    }

    // The broker authorizes a renewal using native playback progress. The
    // courier independently caps every request, window and session.
    pub fn begin(&mut self, now: Instant, renew: bool) -> Result<usize, &'static str> {
        if now.duration_since(self.started) >= LIFETIME || self.total >= SESSION_BYTES {
            return Err("media session exhausted");
        }
        if renew {
            if self.windows >= WINDOWS || self.requests == 0 {
                return Err("invalid media renewal");
            }
            self.windows += 1;
            self.window = now;
            self.requests = 0;
            self.bytes = 0;
        } else if self.needs_renewal(now) {
            return Err("media renewal required");
        }
        self.requests += 1;
        Ok(REPLY.min(SESSION_BYTES - self.total))
    }

    pub fn received(&mut self, bytes: usize) -> Result<(), &'static str> {
        if bytes
            > REPLY
                .min(WINDOW_BYTES - self.bytes)
                .min(SESSION_BYTES - self.total)
        {
            return Err("media response exceeded grant");
        }
        self.bytes += bytes;
        self.total += bytes;
        Ok(())
    }
}

#[test]
fn renewal_boundaries() {
    let start = Instant::now();
    let mut grant = DeliveryBudget::new(start);
    assert!(grant.begin(start, true).is_err());
    for _ in 0..REQUESTS {
        grant.begin(start, false).unwrap();
        grant.received(1).unwrap();
    }
    assert!(grant.begin(start, false).is_err());
    grant.begin(start, true).unwrap();
    grant.received(REPLY).unwrap();
    for _ in 1..WINDOW_BYTES / REPLY {
        grant.begin(start, false).unwrap();
        grant.received(REPLY).unwrap();
    }
    assert!(grant.begin(start, false).is_err());
    grant.begin(start, true).unwrap();
    let later = start + crate::youtube::PLAYER_WINDOW;
    assert!(grant.begin(later, false).is_err());
    grant.begin(later, true).unwrap();
    assert!(grant.begin(start + LIFETIME, true).is_err());
    grant.total = SESSION_BYTES - 1;
    assert_eq!(grant.begin(later, false), Ok(1));
    assert!(grant.received(2).is_err());
    grant.received(1).unwrap();
    assert!(grant.begin(later, true).is_err());

    let mut grant = DeliveryBudget::new(start);
    for window in 0..WINDOWS {
        grant.begin(start, window != 0).unwrap();
        for _ in 1..REQUESTS {
            grant.begin(start, false).unwrap();
        }
    }
    assert!(grant.begin(start, true).is_err());
}

pub fn endpoint(url: &str) -> Option<(&str, &str)> {
    if url.len() > 8192
        || !url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
    {
        return None;
    }
    let (host, query) = url
        .strip_prefix("https://")?
        .split_once("/videoplayback?")?;
    let label = host.strip_suffix(".googlevideo.com")?;
    if label.is_empty()
        || label.len() > 63
        || !label
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || query.is_empty()
    {
        return None;
    }
    Some((host, query))
}

fn fields(query: &str) -> Option<BTreeMap<&str, &str>> {
    let mut map = BTreeMap::new();
    for field in query.split('&') {
        let (k, v) = field.split_once('=')?;
        if k.is_empty()
            || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || map.len() == 128
            || map.insert(k, v).is_some()
        {
            return None;
        }
    }
    Some(map)
}

pub fn issued(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    if json["playabilityStatus"]["status"] != "OK" {
        return None;
    }
    let url = json["streamingData"]["serverAbrStreamingUrl"].as_str()?;
    fields(endpoint(url)?.1)?;
    Some(url.to_owned())
}

pub fn permits(grant: &str, target: &str) -> bool {
    fn matches(grant: &str, target: &str) -> Option<bool> {
        let (host, query) = endpoint(grant)?;
        let (next_host, next_query) = endpoint(target)?;
        if host != next_host {
            return Some(false);
        }
        let base = fields(query)?;
        let mut next = fields(next_query)?;
        let token = |v: &str| {
            !v.is_empty()
                && v.len() <= 256
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        };
        for (k, v) in base {
            let actual = next.remove(k)?;
            if actual != v && !(k == "n" && token(actual)) {
                return Some(false);
            }
        }
        Some(next.into_iter().all(|(k, v)| match k {
            "rn" => v.len() <= 6 && !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()),
            "cpn" => v.len() == 16 && token(v),
            "cver" => {
                v.len() <= 32 && !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit() || c == b'.')
            }
            "alr" => matches!(v, "yes" | "no"),
            _ => false,
        }))
    }
    matches(grant, target) == Some(true)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_budget_renewal_boundaries() {
        let reqs: usize = kani::any();
        let bytes: usize = kani::any();
        let secs: u64 = kani::any();
        let elapsed = Duration::from_secs(secs);
        let renew = budget_needs_renewal(reqs, bytes, elapsed);
        if reqs >= REQUESTS || secs >= crate::youtube::PLAYER_WINDOW.as_secs() {
            assert!(renew);
        }
        if bytes > WINDOW_BYTES {
            assert!(renew);
        }
    }
}

#[test]
fn delivery_is_bound_to_the_authenticated_reply() {
    let grant = "https://rr3.googlevideo.com/videoplayback?id=one&n=old";
    let valid = "https://rr3.googlevideo.com/videoplayback?n=new&id=one&rn=2";
    assert!(permits(grant, valid));
    for bad in [
        valid.replace("rr3", "rr4"),
        valid.replace("id=one", "id=two"),
        format!("{valid}&rn=3"),
        format!("{valid}&x=y"),
        valid.replace("rr3", "user@rr3"),
        valid.replace("rr3", "127.0.0.1/rr3"),
        valid.replace("id=one&", ""),
    ] {
        assert!(!permits(grant, &bad));
    }
}
