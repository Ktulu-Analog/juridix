// ============================================================================
// Juridix — Assistant IA juridique desktop
// ============================================================================
// Auteur  : Pierre COUGET
// Licence : GNU Affero General Public License v3.0 (AGPL-3.0)
//           https://www.gnu.org/licenses/agpl-3.0.html
// Année   : 2026
// ----------------------------------------------------------------------------
// Ce fichier fait partie du projet Juridix.
// Vous pouvez le redistribuer et/ou le modifier selon les termes de la
// licence AGPL-3.0 publiée par la Free Software Foundation.
// ============================================================================

// ============================================================================
// Juridix — Module Juridique — client.rs
// ============================================================================
// PisteClient : OAuth2 client_credentials (PISTE), gestion du token,
// refresh automatique avant expiration.
// Utilisé par legifrance.rs et judilibre.rs.
// ============================================================================

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config;

// ── Constantes PISTE ──────────────────────────────────────────────────────────

const TOKEN_URL: &str = "https://oauth.piste.gouv.fr/api/oauth/token";
/// Base de l'API Légifrance (utilisée par legifrance.rs via `legifrance_base()`).
pub(crate) const LEGIFRANCE_BASE: &str = "https://api.piste.gouv.fr/dila/legifrance/lf-engine-app";
/// Base de l'API Judilibre (utilisée par judilibre.rs via `judilibre_base()`).
pub(crate) const JUDILIBRE_BASE: &str = "https://api.piste.gouv.fr/cassation/judilibre/v1.0";
/// On renouvelle 60 s avant expiration pour avoir une marge confortable.
const REFRESH_MARGIN_SECS: i64 = 60;
/// Attente de base avant une nouvelle tentative après un 429 sans `Retry-After` (doublée à chaque essai).
const BACKOFF_BASE: StdDuration = StdDuration::from_secs(1);
/// Au-delà de cette attente, on n'immobilise pas la requête de l'utilisateur : on échoue
/// tout de suite avec un message clair (la pause reste appliquée aux appels suivants).
const MAX_INLINE_WAIT: StdDuration = StdDuration::from_secs(10);
/// Plafond de la pause partagée, même si le serveur réclame davantage (garde-fou).
const MAX_PENALTY: StdDuration = StdDuration::from_secs(120);

// ── Token interne ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Token {
    access_token: String,
    expires_at: DateTime<Utc>,
}

impl Token {
    fn is_valid(&self) -> bool {
        Utc::now() < self.expires_at - Duration::seconds(REFRESH_MARGIN_SECS)
    }
}

// ── Réponse OAuth2 PISTE ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64, // secondes
}

// ── PisteClient ───────────────────────────────────────────────────────────────

/// Client HTTP partagé pour les API PISTE (Légifrance + JUDILIBRE).
/// Thread-safe : clone du `Arc` pour partager entre handlers Axum.
#[derive(Clone)]
pub struct PisteClient {
    inner: Arc<PisteClientInner>,
}

struct PisteClientInner {
    http: Client,
    client_id: String,
    client_secret: String,
    token: RwLock<Option<Token>>,
    /// URL OAuth2 — toujours `TOKEN_URL` en production, surchargée uniquement
    /// par `new_for_test` (mock Légifrance local dans les tests).
    token_url: String,
    /// Base Légifrance — `None` en production (= `LEGIFRANCE_BASE`).
    legifrance_base: Option<String>,
    /// Base Judilibre — `None` en production (= `JUDILIBRE_BASE`).
    judilibre_base: Option<String>,
    /// Cadence : intervalle minimal entre deux requêtes d'une même API (0 = désactivé).
    min_interval: StdDuration,
    /// Nombre maximal de nouvelles tentatives après un 429.
    max_retries: usize,
    /// Attente de base du backoff exponentiel (sans `Retry-After`).
    backoff_base: StdDuration,
    /// Prochain créneau libre, par API : [Légifrance, Judilibre]. Un 429 le repousse pour
    /// TOUTES les requêtes concurrentes de cette API, pas seulement celle qui l'a reçu.
    gates: [Mutex<Instant>; 2],
}

fn new_gates() -> [Mutex<Instant>; 2] {
    [Mutex::new(Instant::now()), Mutex::new(Instant::now())]
}

/// Lit `Retry-After` : nombre de secondes, ou date HTTP (RFC 2822/7231).
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<StdDuration> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = raw.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then(|| StdDuration::from_secs_f64(secs));
    }
    let at = DateTime::parse_from_rfc2822(raw).ok()?.with_timezone(&Utc);
    Some((at - Utc::now()).to_std().unwrap_or(StdDuration::ZERO))
}

impl PisteClient {
    /// Crée un nouveau PisteClient.
    /// Retourne une erreur si client_id ou client_secret sont vides.
    pub fn new(client_id: String, client_secret: String) -> Result<Self> {
        if client_id.trim().is_empty() || client_secret.trim().is_empty() {
            return Err(anyhow!(
                "PISTE client_id et client_secret sont requis pour l'API juridique"
            ));
        }
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("Impossible de créer le client HTTP PISTE")?;

        Ok(Self {
            inner: Arc::new(PisteClientInner {
                http,
                client_id,
                client_secret,
                token: RwLock::new(None),
                token_url: TOKEN_URL.to_string(),
                legifrance_base: None,
                judilibre_base: None,
                min_interval: StdDuration::from_millis(config::piste_min_interval_ms()),
                max_retries: config::piste_max_retries(),
                backoff_base: BACKOFF_BASE,
                gates: new_gates(),
            }),
        })
    }

    /// Base de l'API Judilibre à utiliser pour ce client.
    pub(crate) fn judilibre_base(&self) -> &str {
        self.inner
            .judilibre_base
            .as_deref()
            .unwrap_or(JUDILIBRE_BASE)
    }

    /// Base de l'API Légifrance à utiliser pour ce client.
    pub(crate) fn legifrance_base(&self) -> &str {
        self.inner
            .legifrance_base
            .as_deref()
            .unwrap_or(LEGIFRANCE_BASE)
    }

    /// Client pointant vers un serveur mock local (tests d'intégration) :
    /// `<base>/oauth/token` pour le token, `<base>/legifrance` et `<base>/judilibre` pour les API.
    #[cfg(test)]
    pub(crate) fn new_for_test(base: &str) -> Self {
        Self {
            inner: Arc::new(PisteClientInner {
                http: Client::new(),
                client_id: "test-id".into(),
                client_secret: "test-secret".into(),
                token: RwLock::new(None),
                token_url: format!("{base}/oauth/token"),
                legifrance_base: Some(format!("{base}/legifrance")),
                judilibre_base: Some(format!("{base}/judilibre")),
                // Pas de cadence ni d'attente dans les tests existants (rapides et déterministes).
                min_interval: StdDuration::ZERO,
                max_retries: 3,
                backoff_base: StdDuration::ZERO,
                gates: new_gates(),
            }),
        }
    }

    /// Même client de test, avec cadence et backoff réglables (tests du limiteur).
    #[cfg(test)]
    pub(crate) fn new_for_test_throttled(
        base: &str,
        min_interval: StdDuration,
        max_retries: usize,
        backoff_base: StdDuration,
    ) -> Self {
        let mut c = Self::new_for_test(base);
        let inner = Arc::get_mut(&mut c.inner).expect("client fraîchement créé");
        inner.min_interval = min_interval;
        inner.max_retries = max_retries;
        inner.backoff_base = backoff_base;
        c
    }

    /// File d'attente de l'API visée par `url` : 1 = Judilibre, 0 = Légifrance.
    fn gate_for(&self, url: &str) -> usize {
        usize::from(url.starts_with(self.judilibre_base()))
    }

    /// Réserve le prochain créneau de l'API visée et attend son tour.
    async fn throttle(&self, gate: usize) {
        let wait = {
            let mut next = self.inner.gates[gate].lock().await;
            let now = Instant::now();
            let slot = (*next).max(now);
            *next = slot + self.inner.min_interval;
            slot - now
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Repousse le prochain créneau de l'API : plus aucune requête ne part avant `delay`.
    async fn penalize(&self, gate: usize, delay: StdDuration) {
        let until = Instant::now() + delay.min(MAX_PENALTY);
        let mut next = self.inner.gates[gate].lock().await;
        if until > *next {
            *next = until;
        }
    }

    /// Envoie une requête en respectant la cadence, et la renvoie après un HTTP 429 en
    /// honorant `Retry-After` (sinon backoff exponentiel). Les autres statuts, succès ou
    /// erreurs, sont rendus tels quels à l'appelant, qui garde sa gestion d'erreur habituelle.
    async fn send_throttled(
        &self,
        method: &str,
        url: &str,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<Response> {
        let gate = self.gate_for(url);
        let mut attempt: usize = 0;
        loop {
            self.throttle(gate).await;
            let resp = build()
                .send()
                .await
                .with_context(|| format!("{method} {url}"))?;
            if resp.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(resp);
            }

            let retry_after = parse_retry_after(resp.headers());
            let backoff = self.inner.backoff_base * 2u32.saturating_pow(attempt as u32);
            let delay = retry_after.unwrap_or(backoff);
            attempt += 1;
            // Même en cas d'abandon, la pause reste appliquée aux requêtes suivantes.
            self.penalize(gate, delay).await;

            if attempt > self.inner.max_retries || delay > MAX_INLINE_WAIT {
                let body = resp.text().await.unwrap_or_default();
                warn!(
                    "[PISTE] {url} — HTTP 429, abandon après {attempt} tentative(s) (Retry-After : {:?}) {body}",
                    retry_after
                );
                return Err(anyhow!(
                    "PISTE {url} — HTTP 429 Too Many Requests : quota dépassé, réessayez dans ~{} s",
                    delay.as_secs().max(1)
                ));
            }
            warn!(
                "[PISTE] {url} — HTTP 429, nouvelle tentative {attempt}/{} dans {:?} (Retry-After : {:?})",
                self.inner.max_retries, delay, retry_after
            );
        }
    }

    /// Retourne un token valide, en obtenant ou renouvelant si nécessaire.
    pub async fn bearer_token(&self) -> Result<String> {
        // Fast path : token existant encore valide
        {
            let guard = self.inner.token.read().await;
            if let Some(tok) = guard.as_ref() {
                if tok.is_valid() {
                    debug!("[PISTE] token cache hit, expires_at={}", tok.expires_at);
                    return Ok(tok.access_token.clone());
                }
            }
        }

        // Slow path : acquisition/renouvellement
        let mut guard = self.inner.token.write().await;
        // Double-check après le write lock
        if let Some(tok) = guard.as_ref() {
            if tok.is_valid() {
                return Ok(tok.access_token.clone());
            }
        }

        info!("[PISTE] Renouvellement du token OAuth2");
        let tok = self.fetch_token().await?;
        let access = tok.access_token.clone();
        *guard = Some(tok);
        Ok(access)
    }

    /// Appel HTTP POST vers l'endpoint OAuth2 PISTE.
    async fn fetch_token(&self) -> Result<Token> {
        let resp = self
            .inner
            .http
            .post(&self.inner.token_url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", &self.inner.client_id),
                ("client_secret", &self.inner.client_secret),
                ("scope", "openid"),
            ])
            .send()
            .await
            .context("Erreur réseau lors de l'obtention du token PISTE")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("Échec OAuth2 PISTE — HTTP {} : {}", status, body));
        }

        let tr: TokenResponse = resp
            .json()
            .await
            .context("Réponse OAuth2 PISTE illisible")?;

        let expires_at = Utc::now() + Duration::seconds(tr.expires_in as i64);
        info!(
            "[PISTE] Token obtenu, expire dans {}s ({})",
            tr.expires_in, expires_at
        );

        Ok(Token {
            access_token: tr.access_token,
            expires_at,
        })
    }

    /// Expose le reqwest::Client sous-jacent pour les appels API métier.
    pub fn http(&self) -> &Client {
        &self.inner.http
    }

    /// Effectue un GET authentifié et retourne le body JSON.
    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let token = self.bearer_token().await?;
        let resp = self
            .send_throttled("GET", url, || {
                self.inner
                    .http
                    .get(url)
                    .bearer_auth(&token)
                    .header("Accept", "application/json")
            })
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("PISTE GET {url} — HTTP {status}: {body}"));
        }

        resp.json::<T>()
            .await
            .with_context(|| format!("Parsing JSON GET {url}"))
    }

    /// Effectue un POST authentifié avec body JSON et retourne le body JSON.
    pub async fn post_json<B, T>(&self, url: &str, body: &B) -> Result<T>
    where
        B: serde::Serialize,
        T: serde::de::DeserializeOwned,
    {
        let token = self.bearer_token().await?;
        let resp = self
            .send_throttled("POST", url, || {
                self.inner
                    .http
                    .post(url)
                    .bearer_auth(&token)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(body)
            })
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            warn!("[PISTE] POST {url} — HTTP {status}: {body_text}");
            return Err(anyhow!("PISTE POST {url} — HTTP {status}: {body_text}"));
        }

        resp.json::<T>()
            .await
            .with_context(|| format!("Parsing JSON POST {url}"))
    }
}

// ── Tests : cadence et reprise après HTTP 429 ─────────────────────────────────

#[cfg(test)]
mod throttle_tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        http::{header::RETRY_AFTER, HeaderMap, HeaderValue},
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};

    #[derive(Default)]
    struct Mock {
        /// (nom de la ressource, instant d'arrivée) de chaque requête API reçue.
        hits: std::sync::Mutex<Vec<(String, Instant)>>,
    }

    impl Mock {
        fn count(&self, name: &str) -> usize {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .filter(|(n, _)| n == name)
                .count()
        }
        fn first(&self, name: &str) -> Instant {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| n == name)
                .unwrap()
                .1
        }
    }

    async fn api(
        State(m): State<Arc<Mock>>,
        Path(name): Path<String>,
    ) -> (StatusCode, HeaderMap, Json<Value>) {
        let n_before = m.count(&name);
        m.hits.lock().unwrap().push((name.clone(), Instant::now()));
        let mut h = HeaderMap::new();
        let throttled = match name.as_str() {
            "flaky" if n_before < 1 => {
                h.insert(RETRY_AFTER, HeaderValue::from_static("0.3"));
                true
            }
            "flaky0" if n_before < 2 => {
                h.insert(RETRY_AFTER, HeaderValue::from_static("0"));
                true
            }
            "long" => {
                h.insert(RETRY_AFTER, HeaderValue::from_static("30"));
                true
            }
            "nohdr" => true,
            _ => false,
        };
        if throttled {
            (
                StatusCode::TOO_MANY_REQUESTS,
                h,
                Json(json!({"message": "quota"})),
            )
        } else {
            (StatusCode::OK, h, Json(json!({"ok": true, "name": name})))
        }
    }

    async fn serve() -> (Arc<Mock>, String) {
        let mock = Arc::new(Mock::default());
        let app = Router::new()
            .route(
                "/oauth/token",
                post(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
            )
            .route("/legifrance/:name", get(api).post(api))
            .route("/judilibre/:name", get(api).post(api))
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (mock, base)
    }

    fn ms(n: u64) -> StdDuration {
        StdDuration::from_millis(n)
    }

    #[test]
    fn retry_after_parsing() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(RETRY_AFTER, HeaderValue::from_str(v).unwrap());
            parse_retry_after(&m)
        };
        assert_eq!(h("2"), Some(StdDuration::from_secs(2)));
        assert_eq!(h(" 0 "), Some(StdDuration::ZERO));
        assert_eq!(h("0.5"), Some(ms(500)));
        // Date HTTP dans le passé : pas d'attente.
        assert_eq!(h("Wed, 21 Oct 2015 07:28:00 GMT"), Some(StdDuration::ZERO));
        // Date HTTP dans le futur : attente positive.
        let future = (Utc::now() + Duration::seconds(30)).to_rfc2822();
        assert!(h(&future).unwrap() > StdDuration::from_secs(20));
        assert_eq!(h("n'importe quoi"), None);
        assert_eq!(h("-3"), None);
        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
    }

    #[tokio::test]
    async fn retries_after_429_and_honors_retry_after() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, StdDuration::ZERO, 3, ms(1));
        let t0 = Instant::now();
        let v: Value = c
            .get_json(&format!("{}/flaky", c.legifrance_base()))
            .await
            .unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(mock.count("flaky"), 2, "1 refus 429 puis 1 succès");
        assert!(
            t0.elapsed() >= ms(280),
            "Retry-After (0,3 s) respecté : {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn post_is_retried_too() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, StdDuration::ZERO, 3, ms(1));
        let v: Value = c
            .post_json(&format!("{}/flaky0", c.legifrance_base()), &json!({"q": 1}))
            .await
            .unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(mock.count("flaky0"), 3, "2 refus puis 1 succès");
    }

    #[tokio::test]
    async fn gives_up_after_max_retries_with_clear_message() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, StdDuration::ZERO, 2, ms(1));
        let err = c
            .get_json::<Value>(&format!("{}/nohdr", c.legifrance_base()))
            .await
            .unwrap_err();
        assert_eq!(mock.count("nohdr"), 3, "1 essai + 2 nouvelles tentatives");
        let msg = err.to_string();
        assert!(
            msg.contains("HTTP 429") && msg.contains("quota dépassé"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn long_retry_after_fails_fast_instead_of_blocking_the_user() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, StdDuration::ZERO, 3, ms(1));
        let t0 = Instant::now();
        let err = c
            .get_json::<Value>(&format!("{}/long", c.legifrance_base()))
            .await
            .unwrap_err();
        assert_eq!(mock.count("long"), 1, "pas de nouvelle tentative");
        assert!(t0.elapsed() < StdDuration::from_secs(2));
        assert!(err.to_string().contains("~30 s"), "{err}");
    }

    #[tokio::test]
    async fn spaces_requests_to_the_same_api() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, ms(80), 3, ms(1));
        let url = format!("{}/ok", c.legifrance_base());
        let t0 = Instant::now();
        let results = futures::future::join_all((0..4).map(|_| c.get_json::<Value>(&url))).await;
        assert!(results.iter().all(|r| r.is_ok()));
        // 4 requêtes simultanées → 1er créneau immédiat, puis +80 ms chacun.
        assert!(t0.elapsed() >= ms(230), "durée {:?}", t0.elapsed());
        let mut times: Vec<Instant> = mock.hits.lock().unwrap().iter().map(|(_, t)| *t).collect();
        times.sort();
        for w in times.windows(2) {
            assert!(w[1] - w[0] >= ms(60), "écart {:?}", w[1] - w[0]);
        }
    }

    #[tokio::test]
    async fn legifrance_and_judilibre_have_separate_queues() {
        let (_mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, ms(400), 3, ms(1));
        let lf = format!("{}/ok", c.legifrance_base());
        let jd = format!("{}/ok", c.judilibre_base());
        // Un 1er appel Légifrance occupe son créneau 400 ms ; Judilibre ne doit pas attendre.
        let _: Value = c.get_json(&lf).await.unwrap();
        let t0 = Instant::now();
        let _: Value = c.get_json(&jd).await.unwrap();
        assert!(
            t0.elapsed() < ms(200),
            "Judilibre a attendu {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn a_429_pauses_concurrent_requests_to_the_same_api() {
        let (mock, base) = serve().await;
        let c = PisteClient::new_for_test_throttled(&base, StdDuration::ZERO, 3, ms(1));
        let flaky = format!("{}/flaky", c.legifrance_base());
        let ok = format!("{}/ok", c.legifrance_base());
        // A reçoit un 429 (Retry-After 0,3 s). B part 100 ms plus tard : il doit attendre la fin de la pause.
        let a = c.get_json::<Value>(&flaky);
        let b = async {
            tokio::time::sleep(ms(100)).await;
            c.get_json::<Value>(&ok).await
        };
        let (ra, rb) = tokio::join!(a, b);
        assert!(ra.is_ok() && rb.is_ok());
        let first_flaky = mock.first("flaky");
        let b_arrival = mock.first("ok");
        assert!(
            b_arrival - first_flaky >= ms(270),
            "B est parti {:?} après le 429 : la pause n'a pas été partagée",
            b_arrival - first_flaky
        );
    }
}
