//! Constrained test registration. The token endpoint is a pinned loopback
//! socket, never an issuer URL received in a callback. No redirect or retry.
use axum::http::{Request, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature,
};
use serde::Deserialize;
use std::{
    net::SocketAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpStream, time::timeout};
use url::Url;

pub(super) struct Registration {
    pub origin: String,
    pub issuer: String,
    pub client: &'static str,
    pub endpoint: SocketAddr,
    pub public_key: [u8; 32],
}

pub(super) fn random() -> Result<String, StatusCode> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(B64.encode(bytes))
}

pub(super) struct Flow {
    pub state: String,
    pub return_to: String,
    verifier: String,
    nonce: String,
    created: Instant,
}

impl Flow {
    pub fn fresh(&self) -> bool {
        self.created.elapsed() < Duration::from_secs(300)
    }
}

#[derive(Deserialize)]
struct Tokens {
    id_token: String,
    token_type: String,
    access_token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    typ: String,
    alg: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    azp: Option<String>,
    nonce: String,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
}

impl Registration {
    pub fn begin(&self, return_to: String) -> Result<(Flow, Url), StatusCode> {
        let flow = Flow {
            state: random()?,
            return_to,
            verifier: random()?,
            nonce: random()?,
            created: Instant::now(),
        };
        let challenge = B64.encode(digest::digest(&digest::SHA256, flow.verifier.as_bytes()));
        let mut url = Url::parse(&format!("{}/authorize", self.issuer))
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("scope", "openid"),
            ("client_id", self.client),
            ("redirect_uri", &self.callback()),
            ("nonce", &flow.nonce),
            ("state", &flow.state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        Ok((flow, url))
    }

    fn callback(&self) -> String {
        format!("{}/auth/callback", self.origin)
    }

    pub async fn subject(&self, flow: &Flow, code: &str) -> Option<String> {
        let tokens = timeout(Duration::from_secs(4), self.exchange(flow, code))
            .await
            .ok()??;
        if !tokens.token_type.eq_ignore_ascii_case("bearer") || tokens.access_token.is_empty() {
            return None;
        }
        // The test issuer signs compact EdDSA JWS with one pinned Ed25519 key.
        // No key discovery, algorithm negotiation, email or role claims.
        let (signed, sig) = tokens.id_token.rsplit_once('.')?;
        let (header, payload) = signed.split_once('.')?;
        let header: Header = serde_json::from_slice(&B64.decode(header).ok()?).ok()?;
        if header.typ != "JWT" || header.alg != "EdDSA" {
            return None;
        }
        signature::UnparsedPublicKey::new(&signature::ED25519, self.public_key)
            .verify(signed.as_bytes(), &B64.decode(sig).ok()?)
            .ok()?;
        let c: Claims = serde_json::from_slice(&B64.decode(payload).ok()?).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        (c.iss == self.issuer
            && c.aud == self.client
            && c.azp.is_none_or(|a| a == self.client)
            && c.nonce == flow.nonce
            && c.iat <= now
            && c.iat >= now.saturating_sub(300)
            && c.exp > now
            && c.exp <= c.iat.saturating_add(300)
            && c.nbf.is_none_or(|n| n <= now)
            && !c.sub.is_empty()
            && c.sub.len() <= 255
            && c.sub.is_ascii()
            && !c.sub.chars().any(char::is_control))
        .then_some(c.sub)
    }

    async fn exchange(&self, flow: &Flow, code: &str) -> Option<Tokens> {
        let body = serde_urlencoded::to_string([
            ("grant_type", "authorization_code"),
            ("client_id", self.client),
            ("redirect_uri", &self.callback()),
            ("code", code),
            ("code_verifier", &flow.verifier),
        ])
        .ok()?;
        let request = Request::post("/token")
            .header("host", self.endpoint.to_string())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("connection", "close")
            .body(Full::new(Bytes::from(body)))
            .ok()?;
        let io = TokioIo::new(TcpStream::connect(self.endpoint).await.ok()?);
        let (mut sender, conn) = http1::handshake(io).await.ok()?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let response = sender.send_request(request).await.ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let data = Limited::new(response.into_body(), 16 * 1024)
            .collect()
            .await
            .ok()?
            .to_bytes();
        serde_json::from_slice(&data).ok()
    }
}
