//! Подписка ChatGPT как апстрим: вход в аккаунт (OAuth с PKCE через браузер или код устройства —
//! публичный клиент Codex CLI), хранение и обновление токенов, вызов моделей через бэкенд Codex
//! (Responses API) с переводом запроса Chat Completions в Responses и ответа — обратно.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::config::ModelCfg;
use crate::crypto::Cipher;
use crate::routing::UpstreamRt;
use crate::upstream::{Delta, DeltaTx, Trace, UpErr, UpOk};
use crate::util::{ct_eq, now_ms, random_bytes, random_token, sha256};

/// Сервер входа OpenAI. Переменная `LMQ_CHATGPT_ISSUER` подменяет его (тесты, свой шлюз).
pub const ISSUER: &str = "https://auth.openai.com";
/// Публичный OAuth-клиент Codex CLI: вход по подписке ChatGPT идёт только через него.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Бэкенд Codex: `…/responses` — модели, `…/models` — их список.
pub const CODEX_BASE: &str = "https://chatgpt.com/backend-api/codex";
const SCOPE: &str = "openid profile email offline_access";
/// Порт, который сервер входа разрешает для возврата в Codex CLI.
pub const CALLBACK_PORT: u16 = 1455;
const ORIGINATOR: &str = "codex_cli_rs";
/// Версия клиента для `…/models?client_version=`. Бэкенд отдаёт только модели, у которых
/// `minimal_client_version` не выше её: при версии Codex CLI на момент написания новые модели
/// пропали бы из списка, как только им поднимут порог. Поэтому — заведомо большая версия.
const CLIENT_VERSION: &str = "99.0.0";
/// Токен обновляется заранее, за 5 минут до истечения.
const REFRESH_MARGIN_MS: i64 = 5 * 60_000;
/// Сколько ждать завершения входа.
const LOGIN_TTL_MS: i64 = 15 * 60_000;
const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
/// Отметка в `learned_drops`: бэкенд требует системный текст в поле `instructions`.
const HOIST: &str = "@instructions";
/// Без этих полей запрос к Responses не имеет смысла — их не убираем.
const ESSENTIAL: &[&str] = &["model", "input", "stream", "store"];

// ------------------------------------------------------------------ аккаунты

/// Аккаунт ChatGPT с токенами. На диске токены зашифрованы (`enc:`).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Account {
    /// `chatgpt_account_id` из токена.
    id: String,
    email: String,
    /// `plus`, `pro`, `team`…
    plan: String,
    access_token: String,
    refresh_token: String,
    id_token: String,
    /// Когда истекает токен доступа, мс.
    expires_at: i64,
    refreshed_at: i64,
    added_at: i64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct AccountsFile {
    accounts: Vec<Account>,
}

/// Окно лимита подписки (`x-codex-primary-*` — короткое, `x-codex-secondary-*` — недельное).
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct LimitWindow {
    pub used_percent: f64,
    pub window_minutes: Option<i64>,
    /// Когда окно сбросится, мс.
    pub resets_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Limits {
    pub primary: Option<LimitWindow>,
    pub secondary: Option<LimitWindow>,
    /// Когда получены, мс.
    pub at: i64,
}

/// Счётчики аккаунта с запуска.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Usage {
    pub requests: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub last_used_at: Option<i64>,
    pub last_error: Option<String>,
}

/// Аккаунт для панели — без токенов.
#[derive(Clone, Debug, Serialize)]
pub struct AccountView {
    pub id: String,
    pub email: String,
    pub plan: String,
    pub expires_at: i64,
    pub refreshed_at: i64,
    pub added_at: i64,
    /// Обновить токен не удалось окончательно — нужен новый вход.
    pub needs_login: bool,
    pub limits: Option<Limits>,
    pub usage: Usage,
}

/// Идущий или недавно завершённый вход.
#[derive(Clone, Debug, Serialize)]
pub struct LoginView {
    /// `browser` | `device`.
    pub kind: &'static str,
    /// Страница входа (браузер) или страница ввода кода (устройство).
    pub url: String,
    pub user_code: Option<String>,
    /// LMQ слушает `localhost:1455` и сам примет возврат из браузера.
    pub listening: bool,
    pub active: bool,
    pub started_at: i64,
    pub expires_at: i64,
    pub error: Option<String>,
    /// Вошли: почта или id аккаунта.
    pub done: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Overview {
    pub accounts: Vec<AccountView>,
    pub login: Option<LoginView>,
}

struct Pending {
    generation: u64,
    kind: &'static str,
    url: String,
    user_code: Option<String>,
    state: String,
    verifier: String,
    redirect_uri: String,
    listening: bool,
    started_at: i64,
    expires_at: i64,
    error: Option<String>,
    done: Option<String>,
    finished_at: Option<i64>,
    cancel: CancellationToken,
}

impl Pending {
    fn view(&self) -> LoginView {
        LoginView {
            kind: self.kind,
            url: self.url.clone(),
            user_code: self.user_code.clone(),
            listening: self.listening,
            active: self.finished_at.is_none(),
            started_at: self.started_at,
            expires_at: self.expires_at,
            error: self.error.clone(),
            done: self.done.clone(),
        }
    }
}

/// Аккаунты ChatGPT, их лимиты и счётчики, идущий вход.
pub struct ChatGpt {
    path: PathBuf,
    cipher: Cipher,
    accounts: Mutex<Vec<Account>>,
    /// Обновление токенов — по одному: сервер входа гасит использованный refresh-токен.
    refreshing: tokio::sync::Mutex<()>,
    limits: Mutex<HashMap<String, Limits>>,
    usage: Mutex<HashMap<String, Usage>>,
    broken: Mutex<HashSet<String>>,
    login: Mutex<Option<Pending>>,
    generation: AtomicU64,
}

impl ChatGpt {
    /// Читает `chatgpt.json`. Испорченный файл не мешает запуску: аккаунтов просто нет.
    pub fn load(path: PathBuf, cipher: Cipher) -> Self {
        let accounts = read_accounts(&path, &cipher).unwrap_or_else(|e| {
            tracing::warn!(file = %path.display(), error = %format!("{e:#}"), "chatgpt accounts not loaded");
            Vec::new()
        });
        Self {
            path,
            cipher,
            accounts: Mutex::new(accounts),
            refreshing: tokio::sync::Mutex::new(()),
            limits: Mutex::new(HashMap::new()),
            usage: Mutex::new(HashMap::new()),
            broken: Mutex::new(HashSet::new()),
            login: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    fn save(&self) -> Result<()> {
        let mut file = AccountsFile { accounts: self.accounts.lock().clone() };
        for a in &mut file.accounts {
            for t in [&mut a.access_token, &mut a.refresh_token, &mut a.id_token] {
                *t = self.cipher.encrypt_str(t);
            }
        }
        let body = serde_json::to_vec_pretty(&file)?;
        crate::config::paths::write_atomic(&self.path, &body, false)?;
        crate::config::paths::restrict_permissions(&self.path)
    }

    pub fn overview(&self) -> Overview {
        Overview { accounts: self.views(), login: self.login_view() }
    }

    pub fn views(&self) -> Vec<AccountView> {
        let limits = self.limits.lock();
        let usage = self.usage.lock();
        let broken = self.broken.lock();
        self.accounts
            .lock()
            .iter()
            .map(|a| AccountView {
                id: a.id.clone(),
                email: a.email.clone(),
                plan: a.plan.clone(),
                expires_at: a.expires_at,
                refreshed_at: a.refreshed_at,
                added_at: a.added_at,
                needs_login: broken.contains(&a.id),
                limits: limits.get(&a.id).cloned(),
                usage: usage.get(&a.id).cloned().unwrap_or_default(),
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.lock().is_empty()
    }

    /// Вошедший аккаунт (он в LMQ один).
    fn current(&self) -> Option<Account> {
        self.accounts.lock().first().cloned()
    }

    /// id вошедшего аккаунта.
    pub fn current_id(&self) -> Option<String> {
        self.current().map(|a| a.id)
    }

    /// Вход есть и действует: апстримам ChatGPT можно выдавать задания. Иначе задания ждут
    /// нового входа в очереди, как ждут запуска движка.
    pub fn usable(&self) -> bool {
        self.current().is_some_and(|a| !self.broken.lock().contains(&a.id))
    }

    /// Сохраняет обновлённые токены, если аккаунт за время обновления не сменили и из него
    /// не вышли: иначе старый аккаунт вытеснил бы новый.
    fn store_refreshed(&self, acc: Account) -> Result<bool> {
        {
            let mut list = self.accounts.lock();
            match list.iter_mut().find(|x| x.id == acc.id) {
                Some(x) => *x = acc,
                None => return Ok(false),
            }
        }
        self.save()?;
        Ok(true)
    }

    /// Сохраняет аккаунт. Аккаунт в LMQ один: вход в другой заменяет прежний — условия
    /// Sign in with ChatGPT запрещают чередовать аккаунты ради обхода лимитов.
    fn upsert(&self, acc: Account) -> Result<()> {
        let replaced: Vec<String> = {
            let mut list = self.accounts.lock();
            let gone = list.iter().filter(|x| x.id != acc.id).map(|x| x.id.clone()).collect();
            list.clear();
            list.push(acc.clone());
            gone
        };
        for id in &replaced {
            self.limits.lock().remove(id);
            self.usage.lock().remove(id);
            self.broken.lock().remove(id);
            tracing::info!(account = %short_id(id), "chatgpt account replaced by a new sign-in");
        }
        self.broken.lock().remove(&acc.id);
        self.save()
    }

    /// Выход из аккаунта: токены удаляются с диска.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let removed = {
            let mut list = self.accounts.lock();
            let before = list.len();
            list.retain(|a| a.id != id);
            list.len() != before
        };
        if removed {
            self.limits.lock().remove(id);
            self.usage.lock().remove(id);
            self.broken.lock().remove(id);
            self.save()?;
        }
        Ok(removed)
    }

    fn note_ok(&self, id: &str, usage: Option<&Value>) {
        let (i, o) = crate::upstream::usage_tokens(usage);
        let mut all = self.usage.lock();
        let u = all.entry(id.to_string()).or_default();
        u.requests += 1;
        u.input_tokens += i;
        u.output_tokens += o;
        u.last_used_at = Some(now_ms());
    }

    fn note_err(&self, id: &str, msg: &str) {
        let mut all = self.usage.lock();
        let u = all.entry(id.to_string()).or_default();
        u.errors += 1;
        u.last_used_at = Some(now_ms());
        u.last_error = Some(msg.to_string());
    }

    fn set_limits(&self, id: &str, l: Limits) {
        self.limits.lock().insert(id.to_string(), l);
    }

    /// Действующий токен доступа и id аккаунта. Истекающий токен обновляется; `force` —
    /// обновить в любом случае (бэкенд ответил 401). Ошибки — для задания, по-английски.
    pub async fn access(&self, http: &reqwest::Client, issuer: &str, force: bool) -> Result<(String, String), String> {
        let acc = self.current().ok_or("ChatGPT: not signed in, sign in in LMQ")?;
        if !force && acc.expires_at - now_ms() > REFRESH_MARGIN_MS {
            return Ok((acc.access_token, acc.id));
        }
        let _guard = self.refreshing.lock().await;
        let cur = self.current().filter(|c| c.id == acc.id).ok_or("ChatGPT account was signed out")?;
        // Пока ждали очереди, токен мог обновить другой запрос.
        if cur.access_token != acc.access_token && cur.expires_at - now_ms() > REFRESH_MARGIN_MS {
            return Ok((cur.access_token, cur.id));
        }
        match refresh_tokens(http, issuer, &cur.refresh_token).await {
            Ok(t) => {
                let next = merge_tokens(cur, t);
                let out = (next.access_token.clone(), next.id.clone());
                match self.store_refreshed(next) {
                    Ok(true) => {}
                    Ok(false) => return Err("ChatGPT account was signed out".into()),
                    Err(e) => tracing::warn!(error = %format!("{e:#}"), "chatgpt tokens not saved"),
                }
                self.broken.lock().remove(&out.1);
                tracing::info!(account = %short_id(&out.1), "chatgpt token refreshed");
                Ok(out)
            }
            Err(RefreshErr::Rejected(msg)) => {
                self.broken.lock().insert(cur.id.clone());
                tracing::warn!(account = %short_id(&cur.id), error = %msg, "chatgpt sign-in expired");
                Err(format!("ChatGPT sign-in expired, sign in again in LMQ ({msg})"))
            }
            Err(RefreshErr::Other(msg)) => Err(format!("ChatGPT token refresh failed: {msg}")),
        }
    }

    pub fn login_view(&self) -> Option<LoginView> {
        let l = self.login.lock();
        let p = l.as_ref()?;
        // Итог входа показывается две минуты.
        if p.finished_at.is_some_and(|t| now_ms() - t > 120_000) {
            return None;
        }
        Some(p.view())
    }

    /// Отмена идущего входа (порт 1455 освобождается).
    pub fn cancel_login(&self) {
        if let Some(p) = self.login.lock().take() {
            p.cancel.cancel();
        }
    }

    fn start(&self, mut p: Pending) -> (u64, LoginView) {
        self.cancel_login();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        p.generation = generation;
        let view = p.view();
        *self.login.lock() = Some(p);
        (generation, view)
    }

    /// Итог входа `generation`; более новый вход не затрагивается.
    fn finish(&self, generation: u64, res: &std::result::Result<String, String>) {
        let mut l = self.login.lock();
        let Some(p) = l.as_mut().filter(|p| p.generation == generation && p.finished_at.is_none()) else { return };
        match res {
            Ok(label) => p.done = Some(label.clone()),
            Err(e) => p.error = Some(e.clone()),
        }
        p.finished_at = Some(now_ms());
        p.listening = false;
        p.cancel.cancel();
    }

    fn set_listening(&self, generation: u64, on: bool) {
        if let Some(p) = self.login.lock().as_mut().filter(|p| p.generation == generation) {
            p.listening = on;
        }
    }

    /// PKCE и адрес возврата идущего входа через браузер.
    fn pending_secrets(&self, generation: Option<u64>) -> Option<(u64, String, String, String)> {
        let l = self.login.lock();
        let p = l.as_ref().filter(|p| p.kind == "browser" && p.finished_at.is_none() && generation.is_none_or(|g| g == p.generation))?;
        Some((p.generation, p.state.clone(), p.verifier.clone(), p.redirect_uri.clone()))
    }
}

fn read_accounts(path: &Path, cipher: &Cipher) -> Result<Vec<Account>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut file: AccountsFile = serde_json::from_slice(&raw).context("chatgpt.json is corrupted")?;
    for a in &mut file.accounts {
        for t in [&mut a.access_token, &mut a.refresh_token, &mut a.id_token] {
            *t = cipher.decrypt_str(t)?;
        }
    }
    file.accounts.retain(|a| !a.id.is_empty());
    Ok(file.accounts)
}

/// Начало id для журнала: целиком он не нужен.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

// --------------------------------------------------------------------- токены

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

/// Полезная нагрузка JWT (подпись не проверяется: токен пришёл напрямую от сервера входа).
fn jwt_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    let bytes = B64URL.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

struct Identity {
    account_id: Option<String>,
    email: String,
    plan: String,
    expires_at: Option<i64>,
}

fn identity(id_token: &str, access_token: &str) -> Identity {
    let idc = jwt_claims(id_token).unwrap_or(Value::Null);
    let acc = jwt_claims(access_token).unwrap_or(Value::Null);
    let both = [&idc, &acc];
    let auth = |c: &Value, k: &str| c["https://api.openai.com/auth"][k].as_str().filter(|s| !s.is_empty()).map(String::from);
    Identity {
        account_id: both.iter().find_map(|c| auth(c, "chatgpt_account_id")),
        email: both.iter().find_map(|c| c["email"].as_str().or(c["https://api.openai.com/profile"]["email"].as_str()).map(String::from)).unwrap_or_default(),
        plan: both.iter().find_map(|c| auth(c, "chatgpt_plan_type")).unwrap_or_default(),
        expires_at: acc["exp"].as_i64().map(|s| s * 1000),
    }
}

fn expiry(t: &TokenResp, ident: &Identity) -> i64 {
    ident.expires_at.or(t.expires_in.map(|s| now_ms() + s * 1000)).unwrap_or_else(|| now_ms() + 3_600_000)
}

/// Аккаунт из ответа на код входа.
fn new_account(t: TokenResp) -> Result<Account> {
    let id_token = t.id_token.clone().unwrap_or_default();
    let ident = identity(&id_token, &t.access_token);
    let Some(id) = ident.account_id.clone() else {
        bail!("Вход прошёл, но в токене нет аккаунта ChatGPT — у этой учётной записи есть подписка?")
    };
    let refresh = t.refresh_token.clone().filter(|r| !r.is_empty()).ok_or_else(|| anyhow!("Сервер входа не выдал refresh-токен — войдите ещё раз"))?;
    let now = now_ms();
    Ok(Account {
        id,
        email: ident.email.clone(),
        plan: ident.plan.clone(),
        expires_at: expiry(&t, &ident),
        access_token: t.access_token,
        refresh_token: refresh,
        id_token,
        refreshed_at: now,
        added_at: now,
    })
}

/// Обновлённые токены поверх прежних: сервер может не прислать новый id- или refresh-токен.
fn merge_tokens(prev: Account, t: TokenResp) -> Account {
    let id_token = t.id_token.clone().filter(|s| !s.is_empty()).unwrap_or(prev.id_token.clone());
    let ident = identity(&id_token, &t.access_token);
    Account {
        email: if ident.email.is_empty() { prev.email.clone() } else { ident.email.clone() },
        plan: if ident.plan.is_empty() { prev.plan.clone() } else { ident.plan.clone() },
        expires_at: expiry(&t, &ident),
        refresh_token: t.refresh_token.clone().filter(|s| !s.is_empty()).unwrap_or(prev.refresh_token.clone()),
        access_token: t.access_token,
        id_token,
        refreshed_at: now_ms(),
        ..prev
    }
}

/// Текст ошибки сервера входа: `error_description`, `error.message` или `error`.
fn auth_error_detail(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    v["error_description"]
        .as_str()
        .or(v["error"]["message"].as_str())
        .or(v["error"].as_str())
        .or(v["message"].as_str())
        .or(v["detail"].as_str())
        .map(String::from)
        .unwrap_or_else(|| crate::upstream::truncate(text.trim(), 200))
}

async fn exchange_code(http: &reqwest::Client, issuer: &str, code: &str, verifier: &str, redirect_uri: &str) -> Result<TokenResp> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", verifier)
        .finish();
    let resp = http
        .post(format!("{issuer}/oauth/token"))
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow!("Сервер входа не ответил: {}", crate::netdiag::error_chain(&e)))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("Сервер входа отказал (HTTP {}): {}", status.as_u16(), auth_error_detail(&text));
    }
    resp.json::<TokenResp>().await.map_err(|e| anyhow!("Ответ сервера входа не разобран: {e}"))
}

enum RefreshErr {
    /// Refresh-токен отозван или истёк: нужен новый вход.
    Rejected(String),
    Other(String),
}

async fn refresh_tokens(http: &reqwest::Client, issuer: &str, refresh_token: &str) -> std::result::Result<TokenResp, RefreshErr> {
    if refresh_token.is_empty() {
        return Err(RefreshErr::Rejected("no refresh token".into()));
    }
    let body = json!({ "client_id": CLIENT_ID, "grant_type": "refresh_token", "refresh_token": refresh_token, "scope": "openid profile email" });
    let resp = http
        .post(format!("{issuer}/oauth/token"))
        .json(&body)
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|e| RefreshErr::Other(crate::netdiag::error_chain(&e)))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = format!("HTTP {}: {}", status.as_u16(), auth_error_detail(&text));
        return Err(if matches!(status.as_u16(), 400 | 401 | 403) { RefreshErr::Rejected(msg) } else { RefreshErr::Other(msg) });
    }
    resp.json::<TokenResp>().await.map_err(|e| RefreshErr::Other(format!("bad token response: {e}")))
}

// ----------------------------------------------------------------------- вход

/// Сервер входа: `LMQ_CHATGPT_ISSUER` или `https://auth.openai.com`.
pub fn issuer(app: &App) -> String {
    app.env_var("LMQ_CHATGPT_ISSUER").filter(|s| !s.trim().is_empty()).unwrap_or_else(|| ISSUER.into()).trim().trim_end_matches('/').to_string()
}

/// Бэкенд Codex для списка моделей вне апстрима: `LMQ_CHATGPT_BASE` или `chatgpt.com`.
pub fn codex_base(app: &App) -> String {
    app.env_var("LMQ_CHATGPT_BASE").filter(|s| !s.trim().is_empty()).unwrap_or_else(|| CODEX_BASE.into()).trim().trim_end_matches('/').to_string()
}

/// Клиент для сервера входа — маршрут `network.upstream`.
fn auth_client(app: &App) -> Result<reqwest::Client> {
    app.net.client(&app.settings().network.upstream, crate::net::Kind::General).map_err(|e| anyhow!("Маршрут к серверу входа: {e}"))
}

fn authorize_url(issuer: &str, redirect_uri: &str, challenge: &str, state: &str) -> String {
    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", state)
        .append_pair("originator", ORIGINATOR)
        .finish();
    format!("{issuer}/oauth/authorize?{q}")
}

/// Вход через браузер: адрес страницы входа. LMQ слушает `localhost:1455` и сам примет
/// возврат; если порт занят или браузер на другой машине — адрес возврата вставляют вручную.
pub async fn login_browser(app: &Arc<App>) -> Result<LoginView> {
    app.chatgpt.cancel_login();
    let verifier = random_token(64);
    let challenge = B64URL.encode(sha256(verifier.as_bytes()));
    let state = random_token(32);
    let redirect_uri = format!("http://localhost:{CALLBACK_PORT}/auth/callback");
    let url = authorize_url(&issuer(app), &redirect_uri, &challenge, &state);
    let mut listeners = Vec::new();
    for addr in [format!("127.0.0.1:{CALLBACK_PORT}"), format!("[::1]:{CALLBACK_PORT}")] {
        if let Ok(l) = TcpListener::bind(&addr).await {
            listeners.push(l);
        }
    }
    if listeners.is_empty() {
        tracing::warn!(port = CALLBACK_PORT, "chatgpt sign-in: callback port is busy, waiting for a pasted address");
    }
    let now = now_ms();
    let cancel = CancellationToken::new();
    let (generation, view) = app.chatgpt.start(Pending {
        generation: 0,
        kind: "browser",
        url,
        user_code: None,
        state,
        verifier,
        redirect_uri,
        listening: !listeners.is_empty(),
        started_at: now,
        expires_at: now + LOGIN_TTL_MS,
        error: None,
        done: None,
        finished_at: None,
        cancel: cancel.clone(),
    });
    if !listeners.is_empty() {
        tokio::spawn(serve_callback(app.clone(), generation, listeners, cancel));
    }
    tracing::info!(listening = view.listening, "chatgpt sign-in started (browser)");
    Ok(view)
}

/// Принимает возврат из браузера на `localhost:1455`, пока вход не завершён.
async fn serve_callback(app: Arc<App>, generation: u64, listeners: Vec<TcpListener>, cancel: CancellationToken) {
    let (tx, mut rx) = mpsc::channel::<TcpStream>(8);
    let mut accepting = Vec::new();
    for l in listeners {
        let (tx, cancel) = (tx.clone(), cancel.clone());
        accepting.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    r = l.accept() => match r {
                        Ok((sock, _)) => if tx.send(sock).await.is_err() { break },
                        Err(_) => break,
                    },
                    _ = cancel.cancelled() => break,
                }
            }
        }));
    }
    drop(tx);
    let deadline = tokio::time::sleep(Duration::from_millis(LOGIN_TTL_MS as u64));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = &mut deadline => {
                app.chatgpt.finish(generation, &Err("Время входа вышло — начните заново".into()));
                break;
            }
            s = rx.recv() => {
                let Some(sock) = s else { break };
                if handle_callback(&app, generation, sock).await {
                    break;
                }
            }
        }
    }
    cancel.cancel();
    for t in accepting {
        let _ = t.await;
    }
    app.chatgpt.set_listening(generation, false);
}

/// Один запрос к порту возврата. `true` — вход завершён (успешно или нет).
async fn handle_callback(app: &Arc<App>, generation: u64, mut sock: TcpStream) -> bool {
    let Some(target) = read_request_target(&mut sock).await else { return false };
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    if path != "/auth/callback" {
        let _ = respond(&mut sock, "404 Not Found", "LMQ", "Not found").await;
        return false;
    }
    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let res = complete_redirect(app, Some(generation), &params).await;
    let (title, text) = match &res {
        Ok(label) => ("Вход выполнен · Signed in".to_string(), format!("{label}. Вкладку можно закрыть и вернуться в LMQ · You can close this tab.")),
        Err(e) => ("Вход не удался · Sign-in failed".to_string(), e.clone()),
    };
    let _ = respond(&mut sock, "200 OK", &title, &text).await;
    true
}

/// Строка запроса `GET <target> HTTP/1.1` (заголовки читаются и отбрасываются).
async fn read_request_target(sock: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let read = async {
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(())
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.ok()??;
    let head = String::from_utf8_lossy(&buf);
    let line = head.lines().next()?;
    let mut it = line.split_whitespace();
    let (_method, target) = (it.next()?, it.next()?);
    Some(target.to_string())
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

async fn respond(sock: &mut TcpStream, status: &str, title: &str, text: &str) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>LMQ</title></head>\
         <body style=\"font:15px/1.5 system-ui,sans-serif;margin:48px;max-width:560px\">\
         <h1 style=\"font-size:20px;font-weight:500\">{}</h1><p>{}</p></body></html>",
        html_escape(title),
        html_escape(text)
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    sock.shutdown().await
}

/// Параметры возврата (`code`, `state` или `error`) → обмен кода на токены → аккаунт.
async fn complete_redirect(app: &Arc<App>, generation: Option<u64>, params: &HashMap<String, String>) -> std::result::Result<String, String> {
    let Some((generation, state, verifier, redirect_uri)) = app.chatgpt.pending_secrets(generation) else {
        return Err("Вход не начат или уже завершён — нажмите «Войти» ещё раз".into());
    };
    let res = async {
        if let Some(e) = params.get("error") {
            return Err(format!("Сервер входа: {}", params.get("error_description").unwrap_or(e)));
        }
        if !ct_eq(params.get("state").map(String::as_str).unwrap_or("").as_bytes(), state.as_bytes()) {
            return Err("Адрес от другой попытки входа — начните заново".into());
        }
        let code = params.get("code").filter(|c| !c.is_empty()).ok_or("В адресе нет кода входа")?;
        let http = auth_client(app).map_err(|e| e.to_string())?;
        let tokens = exchange_code(&http, &issuer(app), code, &verifier, &redirect_uri).await.map_err(|e| e.to_string())?;
        save_new(app, tokens)
    }
    .await;
    app.chatgpt.finish(generation, &res);
    res
}

fn save_new(app: &App, tokens: TokenResp) -> std::result::Result<String, String> {
    let acc = new_account(tokens).map_err(|e| e.to_string())?;
    let label = if acc.email.is_empty() { acc.id.clone() } else { acc.email.clone() };
    let (id, plan) = (acc.id.clone(), acc.plan.clone());
    app.chatgpt.upsert(acc).map_err(|e| format!("Токены не сохранены: {e:#}"))?;
    tracing::info!(account = %short_id(&id), plan = %plan, "chatgpt account signed in");
    // Проверки без входа открыли выключатели апстримов ChatGPT; задания, ждавшие входа, можно выдавать.
    for u in app.routing().upstreams().filter(|u| u.provider == crate::config::Provider::Chatgpt) {
        u.health.reset();
    }
    app.queue.wake.notify_one();
    Ok(label)
}

/// Адрес из строки браузера после входа (`http://localhost:1455/auth/callback?code=…&state=…`)
/// — когда LMQ не может принять возврат сам: другая машина или занятый порт.
pub async fn login_paste(app: &Arc<App>, text: &str) -> Result<LoginView> {
    let text = text.trim();
    let query = text.split_once('?').map(|(_, q)| q).unwrap_or(text);
    let query = query.split('#').next().unwrap_or("");
    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    if !params.contains_key("code") && !params.contains_key("error") {
        bail!("Вставьте адрес целиком — в нём должны быть code= и state=");
    }
    complete_redirect(app, None, &params).await.map_err(|e| anyhow!(e))?;
    app.chatgpt.login_view().ok_or_else(|| anyhow!("Вход завершён"))
}

/// Вход по коду устройства: код вводят на `auth.openai.com/codex/device` с любого устройства.
/// Удобно, когда LMQ работает на сервере без браузера.
pub async fn login_device(app: &Arc<App>) -> Result<LoginView> {
    app.chatgpt.cancel_login();
    let iss = issuer(app);
    let http = auth_client(app)?;
    let resp = http
        .post(format!("{iss}/api/accounts/deviceauth/usercode"))
        .json(&json!({ "client_id": CLIENT_ID }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| anyhow!("Сервер входа не ответил: {}", crate::netdiag::error_chain(&e)))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        bail!("Вход по коду сейчас недоступен — войдите через браузер");
    }
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("Сервер входа отказал (HTTP {}): {}", status.as_u16(), auth_error_detail(&text));
    }
    let v: Value = resp.json().await.map_err(|e| anyhow!("Ответ сервера входа не разобран: {e}"))?;
    let device_id = v["device_auth_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("Сервер входа не выдал код"))?.to_string();
    let user_code =
        v["user_code"].as_str().or(v["usercode"].as_str()).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("Сервер входа не выдал код"))?.to_string();
    let interval = v["interval"].as_u64().or_else(|| v["interval"].as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(5).clamp(1, 30);
    let now = now_ms();
    let cancel = CancellationToken::new();
    let (generation, view) = app.chatgpt.start(Pending {
        generation: 0,
        kind: "device",
        url: format!("{iss}/codex/device"),
        user_code: Some(user_code.clone()),
        state: String::new(),
        verifier: String::new(),
        redirect_uri: String::new(),
        listening: false,
        started_at: now,
        expires_at: now + LOGIN_TTL_MS,
        error: None,
        done: None,
        finished_at: None,
        cancel: cancel.clone(),
    });
    tokio::spawn(poll_device(app.clone(), generation, device_id, user_code, interval, cancel));
    tracing::info!("chatgpt sign-in started (device code)");
    Ok(view)
}

async fn poll_device(app: Arc<App>, generation: u64, device_id: String, user_code: String, interval: u64, cancel: CancellationToken) {
    let iss = issuer(&app);
    let deadline = Instant::now() + Duration::from_millis(LOGIN_TTL_MS as u64);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = cancel.cancelled() => return,
        }
        if Instant::now() > deadline {
            app.chatgpt.finish(generation, &Err("Код устарел — начните вход заново".into()));
            return;
        }
        let Ok(http) = auth_client(&app) else { continue };
        let resp = http
            .post(format!("{iss}/api/accounts/deviceauth/token"))
            .json(&json!({ "device_auth_id": device_id, "user_code": user_code }))
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        // Сеть моргнула — пробуем на следующем круге.
        let Ok(resp) = resp else { continue };
        let status = resp.status().as_u16();
        if matches!(status, 403 | 404) {
            continue;
        }
        let res = if (200..300).contains(&status) {
            match resp.json::<Value>().await {
                Ok(v) => {
                    let code = v["authorization_code"].as_str().unwrap_or("");
                    let verifier = v["code_verifier"].as_str().unwrap_or("");
                    let redirect = format!("{iss}/deviceauth/callback");
                    match exchange_code(&http, &iss, code, verifier, &redirect).await {
                        Ok(t) => save_new(&app, t),
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(format!("Ответ сервера входа не разобран: {e}")),
            }
        } else {
            let text = resp.text().await.unwrap_or_default();
            Err(format!("Сервер входа отказал (HTTP {status}): {}", auth_error_detail(&text)))
        };
        app.chatgpt.finish(generation, &res);
        return;
    }
}

// -------------------------------------------------------- запрос к бэкенду

/// Полный адрес запросов: пусто — бэкенд Codex; `…/codex` → `…/codex/responses`.
pub fn responses_url(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        format!("{CODEX_BASE}/responses")
    } else if s.ends_with("/responses") {
        s.to_string()
    } else {
        format!("{}/responses", s.strip_suffix("/models").unwrap_or(s))
    }
}

fn uuid_from(bytes: &[u8]) -> String {
    let h = hex::encode(&bytes[..16]);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn codex_headers(req: reqwest::RequestBuilder, token: &str, account: &str, session: &str) -> reqwest::RequestBuilder {
    req.bearer_auth(token)
        .header("chatgpt-account-id", account)
        .header("originator", ORIGINATOR)
        .header("OpenAI-Beta", "responses=experimental")
        .header("session_id", session)
}

/// Лимиты подписки из заголовков ответа.
fn parse_limits(h: &reqwest::header::HeaderMap) -> Option<Limits> {
    let get = |k: String| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let window = |p: &str| -> Option<LimitWindow> {
        let used = get(format!("x-codex-{p}-used-percent"))?.parse::<f64>().ok()?;
        let resets_at = get(format!("x-codex-{p}-reset-at"))
            .and_then(|v| v.parse::<i64>().ok())
            .map(|s| s * 1000)
            .or_else(|| get(format!("x-codex-{p}-reset-after-seconds")).and_then(|v| v.parse::<i64>().ok()).map(|s| now_ms() + s * 1000));
        Some(LimitWindow { used_percent: used, window_minutes: get(format!("x-codex-{p}-window-minutes")).and_then(|v| v.parse().ok()), resets_at })
    };
    let (primary, secondary) = (window("primary"), window("secondary"));
    (primary.is_some() || secondary.is_some()).then(|| Limits { primary, secondary, at: now_ms() })
}

fn human_secs(s: i64) -> String {
    let m = (s.max(0) + 59) / 60;
    if m >= 60 { format!("{}h {}m", m / 60, m % 60) } else { format!("{m}m") }
}

/// Ошибка бэкенда: `detail`, `error.message`; у исчерпанного лимита — когда он сбросится.
fn codex_error(status: u16, text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let e = &v["error"];
    let msg = v["detail"]
        .as_str()
        .or(e["message"].as_str())
        .or(e.as_str())
        .or(v["message"].as_str())
        .map(String::from)
        .unwrap_or_else(|| crate::upstream::truncate(text.trim(), 300));
    if status == 429 {
        let resets = e["resets_in_seconds"].as_i64().or_else(|| e["resets_at"].as_i64().map(|t| t - now_ms() / 1000));
        let what = if e["type"].as_str().is_some_and(|t| t.contains("usage_limit")) { "ChatGPT usage limit reached" } else { "ChatGPT rate limit" };
        return match resets {
            Some(s) => format!("{what}, resets in {} ({msg})", human_secs(s)),
            None => format!("{what} ({msg})"),
        };
    }
    msg
}

/// Части содержимого сообщения в формате Responses.
fn parts(content: &Value, assistant: bool) -> Vec<Value> {
    let kind = if assistant { "output_text" } else { "input_text" };
    let text = |t: &str| json!({ "type": kind, "text": t });
    match content {
        Value::String(s) if !s.is_empty() => vec![text(s)],
        Value::Array(list) => list
            .iter()
            .filter_map(|p| match p["type"].as_str() {
                Some("text" | "input_text" | "output_text") => p["text"].as_str().filter(|t| !t.is_empty()).map(text),
                Some("image_url" | "input_image") if !assistant => {
                    let url = p["image_url"]["url"].as_str().or(p["image_url"].as_str())?;
                    let mut img = json!({ "type": "input_image", "image_url": url });
                    if let Some(d) = p["image_url"]["detail"].as_str().or(p["detail"].as_str()) {
                        img["detail"] = json!(d);
                    }
                    Some(img)
                }
                None => p.as_str().filter(|t| !t.is_empty()).map(text),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(list) => list.iter().filter_map(|p| p["text"].as_str().or(p.as_str())).collect::<Vec<_>>().join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn push_message(input: &mut Vec<Value>, m: &Value) {
    let role = m["role"].as_str().unwrap_or("user");
    match role {
        "tool" | "function" => {
            let call_id = m["tool_call_id"].as_str().or(m["name"].as_str()).unwrap_or("");
            input.push(json!({ "type": "function_call_output", "call_id": call_id, "output": content_text(&m["content"]) }));
        }
        "assistant" => {
            let p = parts(&m["content"], true);
            if !p.is_empty() {
                input.push(json!({ "type": "message", "role": "assistant", "content": p }));
            }
            for tc in m["tool_calls"].as_array().into_iter().flatten() {
                let args = match &tc["function"]["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => "{}".into(),
                    other => other.to_string(),
                };
                input.push(json!({ "type": "function_call", "call_id": tc["id"], "name": tc["function"]["name"], "arguments": args }));
            }
        }
        _ => {
            let role = if matches!(role, "system" | "developer") { "developer" } else { "user" };
            let p = parts(&m["content"], false);
            if !p.is_empty() {
                input.push(json!({ "type": "message", "role": role, "content": p }));
            }
        }
    }
}

/// Описание инструмента Chat Completions → Responses (`function` разворачивается).
fn tool_to_responses(t: &Value) -> Option<Value> {
    if t["type"] == "function" && t["function"].is_object() {
        let f = &t["function"];
        let mut out = json!({
            "type": "function",
            "name": f["name"],
            "parameters": if f["parameters"].is_object() { f["parameters"].clone() } else { json!({ "type": "object", "properties": {} }) },
        });
        if let Some(d) = f["description"].as_str() {
            out["description"] = json!(d);
        }
        if let Some(s) = f["strict"].as_bool() {
            out["strict"] = json!(s);
        }
        return Some(out);
    }
    t.is_object().then(|| t.clone())
}

/// Тело Chat Completions (уже с `defaults`/`force` и именем модели) → тело Responses.
/// Системные сообщения идут сообщениями `developer`; параметры выборки (`temperature`,
/// `top_p`, `max_tokens`…) бэкенд подписки не принимает — они не отправляются.
pub fn to_responses(chat: &Map<String, Value>) -> Map<String, Value> {
    let mut input = Vec::new();
    match chat.get("messages").and_then(Value::as_array) {
        Some(msgs) => msgs.iter().for_each(|m| push_message(&mut input, m)),
        None => {
            if let Some(p) = chat.get("prompt").and_then(Value::as_str) {
                input.push(json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": p }] }));
            }
        }
    }
    let mut out = Map::new();
    out.insert("model".into(), chat.get("model").cloned().unwrap_or(Value::Null));
    out.insert("input".into(), Value::Array(input));
    out.insert("stream".into(), json!(true));
    out.insert("store".into(), json!(false));
    let reasoning_obj = chat.get("reasoning").filter(|r| r.is_object());
    let mut reasoning = json!({ "summary": reasoning_obj.and_then(|r| r.get("summary")).cloned().unwrap_or(json!("auto")) });
    if let Some(e) = chat.get("reasoning_effort").and_then(Value::as_str).or(reasoning_obj.and_then(|r| r["effort"].as_str())) {
        reasoning["effort"] = json!(e);
    }
    out.insert("reasoning".into(), reasoning);
    out.insert("include".into(), json!([]));
    let tools: Vec<Value> = chat.get("tools").and_then(Value::as_array).map(|t| t.iter().filter_map(tool_to_responses).collect()).unwrap_or_default();
    if !tools.is_empty() {
        out.insert("tools".into(), Value::Array(tools));
    }
    let choice = match chat.get("tool_choice") {
        Some(Value::String(s)) => json!(s),
        Some(v @ Value::Object(_)) => match v["function"]["name"].as_str().or(v["name"].as_str()) {
            Some(name) => json!({ "type": "function", "name": name }),
            None => json!("auto"),
        },
        _ => json!("auto"),
    };
    out.insert("tool_choice".into(), choice);
    out.insert("parallel_tool_calls".into(), json!(chat.get("parallel_tool_calls").and_then(Value::as_bool).unwrap_or(false)));
    let mut text = Map::new();
    if let Some(v) = chat.get("verbosity").filter(|v| v.is_string()) {
        text.insert("verbosity".into(), v.clone());
    }
    if let Some(rf) = chat.get("response_format") {
        match rf["type"].as_str() {
            Some("json_object") => {
                text.insert("format".into(), json!({ "type": "json_object" }));
            }
            Some("json_schema") => {
                let js = &rf["json_schema"];
                text.insert(
                    "format".into(),
                    json!({ "type": "json_schema", "name": js["name"].as_str().unwrap_or("output"), "schema": js["schema"], "strict": js["strict"].as_bool().unwrap_or(false) }),
                );
            }
            _ => {}
        }
    }
    if !text.is_empty() {
        out.insert("text".into(), Value::Object(text));
    }
    out
}

/// Сообщения `developer` → поле `instructions` (если бэкенд требует его).
fn hoist_instructions(body: &mut Map<String, Value>) {
    let mut sys = Vec::new();
    if let Some(Value::Array(input)) = body.get_mut("input") {
        input.retain(|item| {
            if item["type"] == "message" && item["role"] == "developer" {
                sys.push(content_text(&item["content"]));
                false
            } else {
                true
            }
        });
    }
    let text = sys.into_iter().filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
    body.insert("instructions".into(), json!(if text.is_empty() { "You are a helpful assistant.".to_string() } else { text }));
}

/// Сборка ответа из событий Responses.
#[derive(Default)]
struct RespAcc {
    id: Value,
    text: String,
    reasoning: String,
    /// Вызовы инструментов в форме Chat Completions.
    tools: Vec<Value>,
    /// `item_id` → номер вызова.
    by_item: HashMap<String, usize>,
    /// Вызовы, аргументы которых пришли кусками.
    streamed: HashSet<usize>,
    usage: Option<Value>,
    finish: Option<&'static str>,
    done: bool,
    events: usize,
    emitted: bool,
    text_deltas: bool,
}

/// `usage` Responses → Chat Completions.
fn chat_usage(u: &Value) -> Option<Value> {
    if !u.is_object() {
        return None;
    }
    let (i, o) = (u["input_tokens"].as_u64().unwrap_or(0), u["output_tokens"].as_u64().unwrap_or(0));
    let mut out = json!({ "prompt_tokens": i, "completion_tokens": o, "total_tokens": u["total_tokens"].as_u64().unwrap_or(i + o) });
    if let Some(c) = u["input_tokens_details"]["cached_tokens"].as_u64() {
        out["prompt_tokens_details"] = json!({ "cached_tokens": c });
    }
    if let Some(r) = u["output_tokens_details"]["reasoning_tokens"].as_u64() {
        out["completion_tokens_details"] = json!({ "reasoning_tokens": r });
    }
    Some(out)
}

/// Ошибка из `response.failed` / `error`: исчерпанный лимит — 429, остальное — сбой апстрима.
fn failure(e: &Value) -> UpErr {
    let code = e["code"].as_str().or(e["type"].as_str()).unwrap_or("");
    let msg = e["message"].as_str().unwrap_or("response failed");
    if code.contains("rate_limit") || code.contains("usage_limit") || code.contains("quota") {
        UpErr::Status(429, format!("ChatGPT: {msg}"))
    } else if code.is_empty() {
        UpErr::Bad(msg.to_string())
    } else {
        UpErr::Bad(format!("{msg} ({code})"))
    }
}

impl RespAcc {
    fn emit(&mut self, deltas: Option<&DeltaTx>, d: Delta) {
        if let Some(tx) = deltas {
            let _ = tx.send(d);
            self.emitted = true;
        }
    }

    fn start_tool(&mut self, item: &Value, deltas: Option<&DeltaTx>) -> usize {
        let idx = self.tools.len();
        let call_id = item["call_id"].as_str().or(item["id"].as_str()).unwrap_or("").to_string();
        let name = item["name"].as_str().unwrap_or("").to_string();
        self.tools.push(json!({ "id": call_id, "type": "function", "function": { "name": name, "arguments": "" } }));
        if let Some(id) = item["id"].as_str() {
            self.by_item.insert(id.to_string(), idx);
        }
        self.emit(deltas, Delta::ToolCalls(json!([{ "index": idx, "id": call_id, "type": "function", "function": { "name": name, "arguments": "" } }])));
        idx
    }

    fn event(&mut self, v: &Value, deltas: Option<&DeltaTx>) -> Result<(), UpErr> {
        let delta = v["delta"].as_str().filter(|d| !d.is_empty());
        match v["type"].as_str().unwrap_or("") {
            "response.created" | "response.in_progress" => {
                if self.id.is_null() {
                    self.id = v["response"]["id"].clone();
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = delta {
                    self.text.push_str(d);
                    self.text_deltas = true;
                    self.emit(deltas, Delta::Text(d.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = delta {
                    self.reasoning.push_str(d);
                    self.emit(deltas, Delta::Reasoning(d.to_string()));
                }
            }
            "response.reasoning_summary_part.added" => {
                if !self.reasoning.is_empty() && !self.reasoning.ends_with("\n\n") {
                    self.reasoning.push_str("\n\n");
                    self.emit(deltas, Delta::Reasoning("\n\n".into()));
                }
            }
            "response.output_item.added" => {
                if v["item"]["type"] == "function_call" {
                    self.start_tool(&v["item"], deltas);
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(d), Some(&idx)) = (delta, v["item_id"].as_str().and_then(|id| self.by_item.get(id))) {
                    let joined = format!("{}{d}", self.tools[idx]["function"]["arguments"].as_str().unwrap_or(""));
                    self.tools[idx]["function"]["arguments"] = json!(joined);
                    self.streamed.insert(idx);
                    self.emit(deltas, Delta::ToolCalls(json!([{ "index": idx, "function": { "arguments": d } }])));
                }
            }
            "response.output_item.done" => {
                let item = &v["item"];
                match item["type"].as_str() {
                    Some("function_call") => {
                        let idx = match item["id"].as_str().and_then(|id| self.by_item.get(id)) {
                            Some(&i) => i,
                            None => self.start_tool(item, deltas),
                        };
                        if !self.streamed.contains(&idx) {
                            let args = item["arguments"].as_str().unwrap_or("").to_string();
                            self.tools[idx]["function"]["arguments"] = json!(args);
                            self.emit(deltas, Delta::ToolCalls(json!([{ "index": idx, "function": { "arguments": args } }])));
                        }
                    }
                    // Текст без кусков (бывает у коротких ответов) — целиком из готового сообщения.
                    Some("message") if !self.text_deltas => {
                        let t: String = item["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|p| p["type"] == "output_text")
                            .filter_map(|p| p["text"].as_str())
                            .collect();
                        if !t.is_empty() {
                            self.text.push_str(&t);
                            self.emit(deltas, Delta::Text(t));
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" => {
                if self.id.is_null() {
                    self.id = v["response"]["id"].clone();
                }
                self.usage = chat_usage(&v["response"]["usage"]);
                self.done = true;
            }
            "response.incomplete" => {
                let reason = v["response"]["incomplete_details"]["reason"].as_str().unwrap_or("");
                self.finish = Some(if reason == "content_filter" { "content_filter" } else { "length" });
                self.usage = chat_usage(&v["response"]["usage"]);
                self.done = true;
            }
            "response.failed" => return Err(failure(&v["response"]["error"])),
            "error" => return Err(failure(v.get("error").filter(|e| e.is_object()).unwrap_or(v))),
            _ => {}
        }
        Ok(())
    }

    fn line(&mut self, raw: &[u8], deltas: Option<&DeltaTx>) -> Result<(), UpErr> {
        let line = String::from_utf8_lossy(raw);
        let Some(data) = line.trim().strip_prefix("data:") else { return Ok(()) };
        let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { return Ok(()) };
        self.events += 1;
        self.event(&v, deltas)
    }

    fn finish(self, model: &str) -> (Value, String, Option<Value>) {
        let mut message = json!({ "role": "assistant", "content": self.text });
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        let finish = self.finish.unwrap_or(if self.tools.is_empty() { "stop" } else { "tool_calls" });
        if !self.tools.is_empty() {
            message["tool_calls"] = Value::Array(self.tools);
        }
        let body = json!({
            "id": self.id,
            "object": "chat.completion",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
            "usage": self.usage.clone().unwrap_or(Value::Null),
        });
        (body, self.text, self.usage)
    }
}

async fn read_codex_stream(resp: reqwest::Response, model: &str, deltas: Option<&DeltaTx>) -> Result<(Value, String, Option<Value>), UpErr> {
    let mut acc = RespAcc::default();
    let mut raw: Vec<u8> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    let res: Result<(), UpErr> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| UpErr::Connect(crate::upstream::short_reqwest(&e)))?;
            if acc.events == 0 && raw.len() < 4096 {
                raw.extend_from_slice(&chunk);
            }
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                acc.line(&line, deltas)?;
                if acc.done {
                    return Ok(());
                }
            }
        }
        if !buf.is_empty() {
            acc.line(&buf, deltas)?;
        }
        Ok(())
    }
    .await;
    match res {
        // Часть ответа уже у получателя: повтор на другом апстриме склеил бы два ответа.
        Err(e @ (UpErr::Connect(_) | UpErr::Bad(_))) if acc.emitted => Err(UpErr::Interrupted(e.message())),
        Err(e) => Err(e),
        Ok(()) if acc.done => Ok(acc.finish(model)),
        Ok(()) if acc.events == 0 => {
            Err(UpErr::Bad(format!("not a Responses event stream: {}", crate::upstream::truncate(String::from_utf8_lossy(&raw).trim(), 300))))
        }
        Ok(()) if acc.emitted => Err(UpErr::Interrupted("stream closed before response.completed".into())),
        Ok(()) => Err(UpErr::Bad("stream closed before response.completed".into())),
    }
}

/// Задание на модели подписки ChatGPT. Вызывается диспетчером вместо `upstream::call`.
#[allow(clippy::too_many_arguments)]
pub async fn call(
    app: &App,
    http: &reqwest::Client,
    up: &UpstreamRt,
    payload: &Map<String, Value>,
    model: &ModelCfg,
    timeout: Duration,
    cancel: &CancellationToken,
    deltas: Option<&DeltaTx>,
    trace: Trace<'_>,
) -> Result<UpOk, UpErr> {
    let chat = crate::upstream::build_payload(payload, model, &up.target_model, true);
    // Один чат — один ключ кэша: бэкенд кэширует начало переписки и бережёт лимит.
    let chat_key = payload.get("chat_id").and_then(|c| c.as_i64().map(|n| n.to_string()).or(c.as_str().map(String::from)));
    let session = match &chat_key {
        Some(c) => uuid_from(&sha256(format!("lmq:{}:{c}", up.model).as_bytes())),
        None => uuid_from(&random_bytes::<16>()),
    };
    let mut body = to_responses(&chat);
    if chat_key.is_some() {
        body.insert("prompt_cache_key".into(), json!(session));
    }
    if up.learned_drops.lock().contains(HOIST) {
        hoist_instructions(&mut body);
    }
    let mut dropped: Vec<String> = chat.keys().filter(|k| !matches!(k.as_str(), "model" | "messages" | "stream" | "stream_options")).cloned().collect();
    dropped.retain(|k| !body.contains_key(k) && !matches!(k.as_str(), "reasoning_effort" | "response_format" | "verbosity"));
    for k in up.drop_params.iter().chain(up.learned_drops.lock().iter()) {
        if !ESSENTIAL.contains(&k.as_str()) && body.remove(k).is_some() {
            dropped.push(k.clone());
        }
    }
    let iss = issuer(app);
    let account = app.chatgpt.current_id();
    let started = Instant::now();
    let fut = async {
        let mut force = false;
        let mut refreshed = false;
        for _ in 0..8 {
            let (token, acct) = app.chatgpt.access(http, &iss, force).await.map_err(UpErr::Auth)?;
            force = false;
            if trace.requests {
                let msgs = chat.get("messages").map(crate::admin::messages_summary).unwrap_or(Value::Null);
                let params: Vec<&String> = body.keys().filter(|k| *k != "input").collect();
                if trace.content {
                    let full = crate::upstream::shrink_data_urls(&Value::Object(body.clone())).to_string();
                    tracing::info!(job_id = trace.job_id, upstream = %up.id, url = %up.url, route = %crate::net::describe(&up.route),
                        params = ?params, dropped = ?dropped, messages = %msgs, body = %full, "upstream request");
                } else {
                    tracing::info!(job_id = trace.job_id, upstream = %up.id, url = %up.url, route = %crate::net::describe(&up.route),
                        params = ?params, dropped = ?dropped, messages = %msgs, "upstream request");
                }
            }
            let t = Instant::now();
            let req = codex_headers(http.post(&up.url), &token, &acct, &session).header(reqwest::header::ACCEPT, "text/event-stream").json(&body);
            let resp = req.send().await.map_err(|e| UpErr::Connect(format!("{} ({})", crate::upstream::short_reqwest(&e), crate::net::describe(&up.route))))?;
            if let Some(l) = parse_limits(resp.headers()) {
                app.chatgpt.set_limits(&acct, l);
            }
            let status = resp.status();
            if status.as_u16() == 401 && !refreshed {
                // Токен отозван раньше срока — обновляем и повторяем один раз.
                refreshed = true;
                force = true;
                continue;
            }
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                let msg = codex_error(status.as_u16(), &text);
                if trace.requests {
                    tracing::info!(job_id = trace.job_id, upstream = %up.id, status = status.as_u16(), ms = t.elapsed().as_millis() as u64,
                        body = %crate::upstream::truncate(&text, 2000), "upstream response");
                }
                if matches!(status.as_u16(), 400 | 422) {
                    if msg.to_lowercase().contains("instructions") && !body.contains_key("instructions") {
                        tracing::warn!(job_id = trace.job_id, upstream = %up.id, error = %msg, "chatgpt backend wants instructions, retrying");
                        up.learned_drops.lock().insert(HOIST.into());
                        hoist_instructions(&mut body);
                        continue;
                    }
                    if let Some(p) = crate::upstream::rejected_param(&msg).filter(|p| !ESSENTIAL.contains(&p.as_str()))
                        && body.remove(&p).is_some()
                    {
                        tracing::warn!(job_id = trace.job_id, upstream = %up.id, param = %p, error = %msg, "upstream rejected parameter, retrying without it");
                        up.learned_drops.lock().insert(p.clone());
                        dropped.push(p);
                        continue;
                    }
                }
                return Err(UpErr::Status(status.as_u16(), msg));
            }
            if trace.requests {
                tracing::info!(job_id = trace.job_id, upstream = %up.id, status = status.as_u16(), ms = t.elapsed().as_millis() as u64, stream = true, "upstream response");
            }
            return read_codex_stream(resp, &up.target_model, deltas).await;
        }
        Err(UpErr::Bad("upstream rejected too many parameters".into()))
    };
    let res = tokio::select! {
        r = tokio::time::timeout(timeout, fut) => match r {
            Ok(r) => r,
            Err(_) => Err(UpErr::Timeout(timeout.as_secs())),
        },
        _ = cancel.cancelled() => Err(UpErr::Cancelled),
    };
    if let Some(id) = &account {
        match &res {
            Ok((_, _, usage)) => app.chatgpt.note_ok(id, usage.as_ref()),
            Err(UpErr::Cancelled) => {}
            Err(e) => app.chatgpt.note_err(id, &e.message()),
        }
    }
    res.map(|(body, text, usage)| UpOk { body, text, usage, latency_ms: started.elapsed().as_millis() as i64 })
}

// ------------------------------------------------------ проверка и модели

fn models_url(base: &str) -> String {
    format!("{}/models?client_version={CLIENT_VERSION}", base.trim_end_matches('/'))
}

/// Фоновая проверка: есть ли вход и отвечает ли бэкенд со своим токеном.
pub async fn check(app: &App, http: &reqwest::Client, up: &UpstreamRt) -> (bool, i64, Option<String>) {
    let started = Instant::now();
    let ms = || started.elapsed().as_millis() as i64;
    let (token, acct) = match app.chatgpt.access(http, &issuer(app), false).await {
        Ok(x) => x,
        Err(e) => return (false, ms(), Some(e)),
    };
    let req = codex_headers(http.get(models_url(&up.base_url())), &token, &acct, &uuid_from(&sha256(acct.as_bytes()))).timeout(Duration::from_secs(5));
    match req.send().await {
        Ok(r) => {
            if let Some(l) = parse_limits(r.headers()) {
                app.chatgpt.set_limits(&acct, l);
            }
            match r.status().as_u16() {
                s if s >= 500 => (false, ms(), Some(format!("HTTP {s}"))),
                401 | 403 => (false, ms(), Some("ChatGPT rejected the sign-in".into())),
                _ => (true, ms(), None),
            }
        }
        Err(e) => (false, ms(), Some(crate::upstream::short_reqwest(&e))),
    }
}

/// Модель подписки из `…/models`.
#[derive(Clone, Debug, Serialize)]
pub struct ModelInfo {
    pub slug: String,
    pub name: String,
    pub description: String,
    /// Допустимые `reasoning_effort`.
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub context_window: Option<u64>,
}

/// Модели, доступные вошедшему аккаунту. `base` — `…/backend-api/codex`.
pub async fn list_models(app: &App, http: &reqwest::Client, base: &str) -> Result<Vec<ModelInfo>, String> {
    let (token, acct) = app.chatgpt.access(http, &issuer(app), false).await?;
    let resp = codex_headers(http.get(models_url(base)), &token, &acct, &uuid_from(&sha256(acct.as_bytes())))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| crate::upstream::short_reqwest(&e))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status.as_u16(), codex_error(status.as_u16(), &text)));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("bad models response: {e}"))?;
    let mut list: Vec<(i64, ModelInfo)> = v["models"]
        .as_array()
        .or(v["data"].as_array())
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"].as_str() != Some("hide"))
        .filter_map(|m| {
            let slug = m["slug"].as_str().or(m["id"].as_str())?.to_string();
            let efforts = m["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l["effort"].as_str().or(l.as_str()).map(String::from))
                .collect();
            Some((
                m["priority"].as_i64().unwrap_or(i64::MAX),
                ModelInfo {
                    name: m["display_name"].as_str().unwrap_or(&slug).to_string(),
                    description: m["description"].as_str().unwrap_or("").to_string(),
                    efforts,
                    default_effort: m["default_reasoning_level"].as_str().map(String::from),
                    context_window: m["context_window"].as_u64(),
                    slug,
                },
            ))
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.slug.cmp(&b.1.slug)));
    list.dedup_by(|a, b| a.1.slug == b.1.slug);
    Ok(list.into_iter().map(|(_, m)| m).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: Value) -> String {
        format!("{}.{}.sig", B64URL.encode(b"{\"alg\":\"none\"}"), B64URL.encode(claims.to_string()))
    }

    #[test]
    fn identity_from_tokens() {
        let id = jwt(json!({"email": "a@b.c", "https://api.openai.com/auth": {"chatgpt_account_id": "acc-1", "chatgpt_plan_type": "plus"}}));
        let access = jwt(json!({"exp": 2_000_000_000}));
        let i = identity(&id, &access);
        assert_eq!(i.account_id.as_deref(), Some("acc-1"));
        assert_eq!((i.email.as_str(), i.plan.as_str()), ("a@b.c", "plus"));
        assert_eq!(i.expires_at, Some(2_000_000_000_000));
        // Без id-токена аккаунт ищется в токене доступа.
        let access = jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acc-2"}}));
        assert_eq!(identity("", &access).account_id.as_deref(), Some("acc-2"));
        assert!(identity("garbage", "x.y").account_id.is_none());
    }

    #[test]
    fn authorize_url_has_pkce_and_codex_params() {
        let u = authorize_url("https://auth.example", "http://localhost:1455/auth/callback", "CH", "ST");
        let parsed = url::Url::parse(&u).unwrap();
        let q: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(parsed.path(), "/oauth/authorize");
        assert_eq!(q["client_id"], CLIENT_ID);
        assert_eq!(q["redirect_uri"], "http://localhost:1455/auth/callback");
        assert_eq!((q["code_challenge"].as_str(), q["code_challenge_method"].as_str(), q["state"].as_str()), ("CH", "S256", "ST"));
        assert_eq!(q["scope"], SCOPE);
        assert_eq!(q["codex_cli_simplified_flow"], "true");
    }

    #[test]
    fn responses_url_rules() {
        assert_eq!(responses_url(""), "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(responses_url("http://h/backend-api/codex/"), "http://h/backend-api/codex/responses");
        assert_eq!(responses_url("http://h/codex/responses"), "http://h/codex/responses");
        assert_eq!(responses_url("http://h/codex/models"), "http://h/codex/responses");
    }

    #[test]
    fn chat_request_becomes_responses() {
        let chat: Map<String, Value> = serde_json::from_value(json!({
            "model": "gpt-5",
            "temperature": 0.7, "max_tokens": 100, "reasoning_effort": "low",
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": [{"type": "text", "text": "what is it?"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA", "detail": "low"}}]},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":1}"}}]},
                {"role": "tool", "tool_call_id": "call_1", "content": "42"},
                {"role": "assistant", "content": "It is 42"}
            ],
            "tools": [{"type": "function", "function": {"name": "lookup", "description": "find", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "lookup"}},
            "response_format": {"type": "json_object"}
        }))
        .unwrap();
        let r = to_responses(&chat);
        assert_eq!(r["model"], "gpt-5");
        assert_eq!((r["stream"].clone(), r["store"].clone()), (json!(true), json!(false)));
        assert!(!r.contains_key("temperature") && !r.contains_key("max_tokens") && !r.contains_key("instructions"));
        assert_eq!(r["reasoning"], json!({"summary": "auto", "effort": "low"}));
        let input = r["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "be brief"}]}));
        assert_eq!(input[1]["content"][1], json!({"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "low"}));
        assert_eq!(input[2], json!({"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":1}"}));
        assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_1", "output": "42"}));
        assert_eq!(input[4]["content"][0], json!({"type": "output_text", "text": "It is 42"}));
        assert_eq!(r["tools"][0], json!({"type": "function", "name": "lookup", "parameters": {"type": "object"}, "description": "find"}));
        assert_eq!(r["tool_choice"], json!({"type": "function", "name": "lookup"}));
        assert_eq!(r["text"]["format"]["type"], "json_object");

        let mut body = r.clone();
        hoist_instructions(&mut body);
        assert_eq!(body["instructions"], "be brief");
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn events_are_assembled() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut acc = RespAcc::default();
        let sse = [
            r#"data: {"type":"response.created","response":{"id":"resp_1"}}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","delta":"thinking"}"#,
            r#"data: {"type":"response.output_text.delta","delta":"Hel"}"#,
            r#"data: {"type":"response.output_text.delta","delta":"lo"}"#,
            r#"data: {"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_9","name":"lookup","arguments":""}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"q\""}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":":1}"}"#,
            r#"data: {"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_9","name":"lookup","arguments":"{\"q\":1}"}}"#,
            r#"data: {"type":"response.completed","response":{"id":"resp_1","usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15,"output_tokens_details":{"reasoning_tokens":3}}}}"#,
        ];
        for l in sse {
            acc.line(l.as_bytes(), Some(&tx)).unwrap();
        }
        assert!(acc.done);
        let (body, text, usage) = acc.finish("gpt-5");
        assert_eq!(text, "Hello");
        assert_eq!(body["id"], "resp_1");
        let msg = &body["choices"][0]["message"];
        assert_eq!(msg["reasoning_content"], "thinking");
        assert_eq!(msg["tool_calls"][0], json!({"id": "call_9", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":1}"}}));
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            usage.unwrap(),
            json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15, "completion_tokens_details": {"reasoning_tokens": 3}})
        );
        let mut kinds = Vec::new();
        while let Ok(d) = rx.try_recv() {
            kinds.push(match d {
                Delta::Text(_) => "text",
                Delta::Reasoning(_) => "reasoning",
                Delta::ToolCalls(_) => "tools",
            });
        }
        assert_eq!(kinds, ["reasoning", "text", "text", "tools", "tools", "tools"]);
    }

    #[test]
    fn failures_and_limits() {
        let mut acc = RespAcc::default();
        let e = acc.line(br#"data: {"type":"response.failed","response":{"error":{"code":"usage_limit_reached","message":"limit"}}}"#, None).unwrap_err();
        assert!(matches!(e, UpErr::Status(429, _)), "{e:?}");
        let e = RespAcc::default().line(br#"data: {"type":"error","error":{"message":"boom"}}"#, None).unwrap_err();
        assert!(matches!(e, UpErr::Bad(ref m) if m == "boom"), "{e:?}");
        assert!(
            codex_error(429, r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":3700}}"#)
                .contains("resets in 1h 2m")
        );
        assert_eq!(codex_error(400, r#"{"detail":"Unsupported parameter: max_output_tokens"}"#), "Unsupported parameter: max_output_tokens");

        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-codex-primary-used-percent", "12.5".parse().unwrap());
        h.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        h.insert("x-codex-primary-reset-at", "2000000000".parse().unwrap());
        h.insert("x-codex-secondary-used-percent", "40".parse().unwrap());
        let l = parse_limits(&h).unwrap();
        assert_eq!(l.primary, Some(LimitWindow { used_percent: 12.5, window_minutes: Some(300), resets_at: Some(2_000_000_000_000) }));
        assert_eq!(l.secondary.unwrap().used_percent, 40.0);
        assert!(parse_limits(&reqwest::header::HeaderMap::new()).is_none());
    }

    #[test]
    fn accounts_file_is_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chatgpt.json");
        let cg = ChatGpt::load(path.clone(), Cipher::new(&[3u8; 32]));
        cg.upsert(Account { id: "acc".into(), access_token: "secret-access".into(), refresh_token: "secret-refresh".into(), ..Default::default() }).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("secret-") && raw.contains("enc:"), "{raw}");
        let back = ChatGpt::load(path, Cipher::new(&[3u8; 32]));
        assert_eq!(back.current().unwrap().refresh_token, "secret-refresh");
        // Аккаунт один: вход в другой заменяет прежний.
        back.upsert(Account { id: "other".into(), ..Default::default() }).unwrap();
        assert_eq!(back.views().iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["other"]);
        assert!(back.remove("other").unwrap());
        assert!(back.is_empty());
    }
}
