use std::{
    collections::{HashMap, HashSet},
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use kaspa_addresses::{Address, Prefix};
use qrcode::{QrCode, render::svg};
use serde::Deserialize;
use serde_json::{Value, json};
use zkas_payment_gateway::{CreateInvoice, Gateway, GatewaySnapshot, Invoice, WebhookEvent, sign_webhook};

#[derive(Clone)]
struct Config {
    listen: SocketAddr,
    public_url: String,
    api_key: String,
    fvk: [u8; 96],
    prefix: Prefix,
    state_file: PathBuf,
    walletd_url: String,
    wallet_token: String,
    webhook_url: Option<String>,
    webhook_secret: String,
}

#[derive(Clone)]
struct AppState {
    config: Config,
    gateway: Arc<Mutex<Gateway>>,
    http: reqwest::Client,
    chain: Arc<Mutex<ChainView>>,
}

/// What the last wallet poll saw. A client that settles payments by depth (the BTCPay plugin)
/// needs the tip the depths are measured against, and how old that reading is: a tip from a poll
/// that has been failing for minutes must not move anything to settled.
#[derive(Clone, Default)]
struct ChainView {
    tip_daa: u64,
    synced: bool,
    /// Unix seconds of the last poll that completed; 0 before the first.
    observed_at: u64,
    last_error: Option<String>,
}

/// `serverTime` is the gateway's clock at the moment of the answer, so a client measures the age
/// of `observedAt` without trusting its own clock to agree with the gateway's.
fn chain_json(chain: &ChainView) -> Value {
    json!({
        "tipDaaScore": chain.tip_daa,
        "walletSynced": chain.synced,
        "observedAt": chain.observed_at,
        "serverTime": now(),
        "lastError": chain.last_error,
    })
}

/// Most orders one query may name. Bounds the work one request can ask of the state lock.
const MAX_QUERY_ORDERS: usize = 500;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueryBody {
    order_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateInvoiceBody {
    order_id: String,
    amount_sompi: String,
    expires_in: Option<u64>,
    required_blue_score: Option<u64>,
    redirect_url: Option<String>,
    metadata: Option<HashMap<String, String>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn api_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message.into() })))
}

/// Length-checked, difference-accumulating comparison. `==` on `str` short-circuits at the first
/// differing byte, which turns the merchant API key into a timing oracle; this leaks only the
/// length. Not worth a new dependency, but not worth leaving either.
fn secret_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, state: &AppState) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|key| secret_eq(key.as_bytes(), state.config.api_key.as_bytes()))
}

async fn create_invoice(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateInvoiceBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !authorized(&headers, &state) {
        return Err(api_error(StatusCode::UNAUTHORIZED, "invalid API key"));
    }
    let amount_sompi = body
        .amount_sompi
        .parse::<u64>()
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "amountSompi must be an unsigned decimal u64 string"))?;
    let idempotency_key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_owned);
    let invoice = {
        let mut gateway = state.gateway.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?;
        let invoice = gateway
            .create_invoice(CreateInvoice {
                order_id: body.order_id,
                amount_sompi,
                now: now(),
                expires_in: body.expires_in.unwrap_or(900),
                required_blue_score: body.required_blue_score.unwrap_or(10),
                redirect_url: body.redirect_url,
                metadata: body.metadata.unwrap_or_default(),
                idempotency_key,
            })
            .map_err(|error| match error {
                zkas_payment_gateway::GatewayError::IdempotencyMismatch => {
                    api_error(StatusCode::CONFLICT, "this Idempotency-Key was used for a different order or amount")
                }
                error => api_error(StatusCode::BAD_REQUEST, error.to_string()),
            })?;
        persist(&state.config.state_file, &gateway.snapshot()).map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error))?;
        invoice
    };
    // The caller holds the API key, so it gets the merchant view: a client can then check the
    // depth the invoice was created with before showing its address.
    Ok(Json(invoice_full_json(&invoice)))
}

/// Public for the checkout page, which polls it by the invoice's unguessable id. With the API key
/// it also carries the payments and the chain tip, which the public view leaves out.
async fn get_invoice(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let full = authorized(&headers, &state);
    let chain = state.chain.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?.clone();
    let gateway = state.gateway.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?;
    let invoice = gateway.invoice(&id).ok_or_else(|| api_error(StatusCode::NOT_FOUND, "invoice not found"))?;
    if !full {
        return Ok(Json(invoice_json(invoice)));
    }
    let mut body = invoice_full_json(invoice);
    body["chain"] = chain_json(&chain);
    Ok(Json(body))
}

/// `GET /api/v1/invoices?orderId=…` — every invoice created for one order, with payments, and the
/// chain tip they are measured against, read under one lock so the two agree.
async fn list_invoices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !authorized(&headers, &state) {
        return Err(api_error(StatusCode::UNAUTHORIZED, "invalid API key"));
    }
    let order_id = query
        .get("orderId")
        .filter(|id| !id.is_empty())
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "orderId is required"))?;
    let chain = state.chain.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?.clone();
    let gateway = state.gateway.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?;
    let invoices: Vec<Value> = gateway.invoices_for_order(order_id).into_iter().map(invoice_full_json).collect();
    Ok(Json(json!({ "chain": chain_json(&chain), "invoices": invoices })))
}

/// `POST /api/v1/invoices/query` with `{"orderIds": [...]}` — the batch form of `list_invoices`,
/// for a client that watches many open orders at once. One chain reading for all of them.
async fn query_invoices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<QueryBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !authorized(&headers, &state) {
        return Err(api_error(StatusCode::UNAUTHORIZED, "invalid API key"));
    }
    if body.order_ids.len() > MAX_QUERY_ORDERS {
        return Err(api_error(StatusCode::BAD_REQUEST, format!("at most {MAX_QUERY_ORDERS} orderIds per query")));
    }
    let wanted: HashSet<&str> = body.order_ids.iter().map(String::as_str).filter(|id| !id.is_empty()).collect();
    let chain = state.chain.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?.clone();
    let gateway = state.gateway.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?;
    let invoices: Vec<Value> =
        wanted.into_iter().flat_map(|order_id| gateway.invoices_for_order(order_id)).map(invoice_full_json).collect();
    Ok(Json(json!({ "chain": chain_json(&chain), "invoices": invoices })))
}

/// `GET /api/v1/status` — whether the gateway can currently see the chain.
async fn status(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !authorized(&headers, &state) {
        return Err(api_error(StatusCode::UNAUTHORIZED, "invalid API key"));
    }
    let chain = state.chain.lock().map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"))?.clone();
    Ok(Json(json!({
        "network": network_name(state.config.prefix),
        "now": now(),
        "chain": chain_json(&chain),
    })))
}

fn network_name(prefix: Prefix) -> &'static str {
    match prefix {
        Prefix::Mainnet => "mainnet",
        Prefix::Testnet => "testnet",
        Prefix::Simnet => "simnet",
        Prefix::Devnet => "devnet",
        #[allow(unreachable_patterns)]
        _ => "other",
    }
}

async fn checkout(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> impl IntoResponse {
    let invoice = state.gateway.lock().ok().and_then(|gateway| gateway.invoice(&id).cloned());
    let Some(invoice) = invoice else { return (StatusCode::NOT_FOUND, Html(String::from("invoice not found"))).into_response() };
    let amount = format_units(invoice.amount_sompi);
    // The wallet parses `?amount=` as a DECIMAL ZKAS coin value (e.g. `1.5`), not
    // sompi — encoding raw sompi here made the payer's wallet prefill a
    // 100,000,000x overpayment. Use the same decimal string we display.
    let payment_uri = format!("{}?amount={}", invoice.address, amount);
    let qr = QrCode::new(payment_uri.as_bytes())
        .map(|code| code.render::<svg::Color>().min_dimensions(220, 220).build())
        .unwrap_or_default();
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Pay with ZKAS</title><style>body{{font:16px system-ui;background:#0b1020;color:#eef;display:grid;place-items:center;min-height:100vh}}main{{max-width:560px;padding:32px;background:#151c31;border-radius:18px;text-align:center}}svg{{background:white;padding:10px;border-radius:12px}}code{{word-break:break-all;background:#080c17;padding:12px;display:block;border-radius:8px;text-align:left}}button{{padding:12px;margin-top:10px}}.status{{font-size:1.2rem}}.eta{{margin:18px 0 0;color:#8e96ab;font-size:.78rem}}</style></head><body><main><h1>Pay with ZKAS</h1><div>{qr}</div><p>Send exactly <strong>{amount} ZKAS</strong></p><code id="address">{address}</code><button onclick="navigator.clipboard.writeText(document.getElementById('address').textContent)">Copy address</button><p class="status" id="status">Waiting for payment…</p><p class="eta">After payment is detected, credit usually appears within 2–3 minutes.</p></main><script>const id={id:?};setInterval(async()=>{{const r=await fetch('/api/v1/invoices/'+id);const i=await r.json();document.getElementById('status').textContent=i.status;if((i.status==='confirmed'||i.status==='overpaid')&&i.redirectUrl)setTimeout(()=>location.href=i.redirectUrl,1200)}},3000)</script></body></html>"#,
        address = invoice.address
    );
    Html(html).into_response()
}

fn invoice_json(invoice: &Invoice) -> Value {
    json!({
        "id": invoice.id,
        "orderId": invoice.order_id,
        "address": invoice.address,
        "amountSompi": invoice.amount_sompi.to_string(),
        "paidSompi": invoice.paid_sompi.to_string(),
        "status": invoice.status,
        "createdAt": invoice.created_at,
        "expiresAt": invoice.expires_at,
        "checkoutUrl": invoice.checkout_url,
        "redirectUrl": invoice.redirect_url,
        "metadata": invoice.metadata,
    })
}

/// The merchant's view: the public fields plus each payment, the depth this invoice requires, and
/// the address index (so a merchant can check the address against their own wallet).
fn invoice_full_json(invoice: &Invoice) -> Value {
    let mut body = invoice_json(invoice);
    body["requiredBlueScore"] = json!(invoice.required_blue_score);
    body["diversifierIndex"] = json!(invoice.diversifier_index);
    body["payments"] = Value::Array(
        invoice
            .payments
            .iter()
            .map(|payment| {
                json!({
                    "transactionId": hex::encode(payment.transaction_id),
                    "amountSompi": payment.amount_sompi.to_string(),
                    "daaScore": payment.daa_score,
                })
            })
            .collect(),
    );
    body
}

fn format_units(value: u64) -> String {
    let whole = value / 100_000_000;
    let fractional = format!("{:08}", value % 100_000_000).trim_end_matches('0').to_owned();
    if fractional.is_empty() { whole.to_string() } else { format!("{whole}.{fractional}") }
}

fn persist(path: &Path, snapshot: &GatewaySnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec(snapshot).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    fs::rename(temporary, path).map_err(|error| error.to_string())
}

async fn observer(state: AppState) {
    loop {
        let result = poll_wallet(&state).await;
        if let Ok(mut chain) = state.chain.lock() {
            match &result {
                // The tip is published only with the payments read in the same poll, so a client
                // never measures a payment against a tip that poll did not see.
                Ok((tip, synced)) => {
                    *chain = ChainView { tip_daa: *tip, synced: *synced, observed_at: now(), last_error: None };
                }
                // A failed poll keeps the last good tip and its age: clients judge staleness.
                Err(error) => chain.last_error = Some(error.clone()),
            }
        }
        if let Err(error) = result {
            eprintln!("gateway wallet observer: {error}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// The node's current virtual DAA score, via walletd `/api/status`. This is the
/// confirmation reference: an invoice is `Confirmed` only once the tip is
/// `required_blue_score` DAA beyond the paying transaction. Walletd's history
/// exposes each payment's DAA score (not its blue score), so confirmations are
/// measured in selected-chain DAA depth — monotonic and reorg-safe.
/// The node tip as walletd reports it, and whether walletd's view is complete enough to judge a
/// payment's absence (synced and not reloading). A zero tip is no tip: walletd reports it while
/// it starts, and using it would make every payment shallow.
async fn node_tip_daa(state: &AppState) -> Result<(u64, bool), String> {
    let response = state
        .http
        .get(format!("{}/api/status", state.config.walletd_url.trim_end_matches('/')))
        .header("x-wallet-token", &state.config.wallet_token)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("walletd status returned {}", response.status()));
    }
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    let tip = body.get("daa_score").and_then(Value::as_u64).ok_or_else(|| "walletd status missing daa_score".to_string())?;
    if tip == 0 {
        return Err("walletd reports no tip yet".to_string());
    }
    let synced = body.get("synced").and_then(Value::as_bool).unwrap_or(false)
        && !body.get("loading").and_then(Value::as_bool).unwrap_or(true);
    Ok((tip, synced))
}

/// What one `received` history row paid each of our addresses, summed per address.
///
/// One transaction can pay several invoices (a payer settling two at once). walletd lists each
/// output in `credits`; the row's own `amountSompiExact` is their SUM and its `recipient` names
/// one address (or none, on newer walletd). Crediting the row-level pair put the whole sum on one
/// invoice and nothing on the other. A row without a breakdown (a walletd older than the credits)
/// falls back to that pair, as before: exact only for a payment to one address. A breakdown that
/// does not add up to the row is not credited at all.
fn row_payments(row: &Value) -> Option<Vec<([u8; 43], u64)>> {
    let exact = |v: &Value| v.get("amountSompiExact").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok());
    let address = |v: &Value| {
        let a = Address::try_from(v.get("recipient")?.as_str()?).ok()?;
        <[u8; 43]>::try_from(a.payload.as_slice()).ok()
    };
    let total = exact(row).or_else(|| row.get("amountSompi").and_then(Value::as_u64))?;
    let credits = row.get("credits").and_then(Value::as_array).filter(|c| !c.is_empty());
    let Some(credits) = credits else {
        return Some(vec![(address(row)?, total)]);
    };
    let mut parts: Vec<([u8; 43], u64)> = Vec::new();
    let mut sum: u64 = 0;
    for credit in credits {
        let (raw, amount) = (address(credit)?, exact(credit)?);
        sum = sum.checked_add(amount)?;
        match parts.iter_mut().find(|(r, _)| *r == raw) {
            Some((_, a)) => *a = a.checked_add(amount)?,
            None => parts.push((raw, amount)),
        }
    }
    (sum == total).then_some(parts)
}

/// When a payment happened: its block's time (walletd reports milliseconds), never later than
/// now. Without one, now — the old behaviour.
fn paid_at(row: &Value) -> u64 {
    row.get("timestamp").and_then(Value::as_u64).map(|ms| ms / 1000).filter(|t| *t > 0).unwrap_or_else(now).min(now())
}

async fn poll_wallet(state: &AppState) -> Result<(u64, bool), String> {
    // Fetch the tip first: without a real reference every payment would confirm
    // instantly (the old code fabricated `daa + 10_000` / `u64::MAX` as the
    // sink), so a merchant would treat a 0-conf payment as final. On a failed
    // fetch we skip this cycle rather than over-confirm.
    let (tip_daa, wallet_synced) = node_tip_daa(state).await?;
    // This fast path is additive. A temporary endpoint failure must never stop
    // the settled-history path that has always been the final source of truth.
    let pending_body: Value = match state
        .http
        .get(format!("{}/api/wallet/pending-receipts", state.config.walletd_url.trim_end_matches('/')))
        .header("x-wallet-token", &state.config.wallet_token)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => match response.json().await {
            Ok(body) => body,
            Err(error) => {
                eprintln!("gateway pending-receipt decode: {error}");
                Value::Null
            }
        },
        // A walletd without the endpoint (every build since 14 Oct 2026) has no near-tip view to
        // offer: that is an empty fast path, not a failed read. Read as a failure it disabled the
        // reorg retraction below for good.
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => json!({ "rows": [] }),
        Ok(response) => {
            eprintln!("gateway pending receipts returned {}", response.status());
            Value::Null
        }
        Err(error) => {
            eprintln!("gateway pending receipts: {error}");
            Value::Null
        }
    };
    let response = state
        .http
        .get(format!("{}/api/wallet/history?limit=5000", state.config.walletd_url.trim_end_matches('/')))
        .header("x-wallet-token", &state.config.wallet_token)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("walletd history returned {}", response.status()));
    }
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    let mut events = Vec::new();
    // Every txid this cycle actually saw on chain, for the reorg reconciliation below.
    let mut seen_txids: HashSet<[u8; 32]> = HashSet::new();
    {
        let mut gateway = state.gateway.lock().map_err(|_| "state lock poisoned")?;
        // Near-tip receipts are already decrypted from selected-chain blocks but
        // intentionally are not in settled wallet history for ~200 blue scores.
        // Require ten DAA of continuous chain inclusion before observing them;
        // a receipt reorged out before then simply disappears and is never credited.
        for row in pending_body.get("rows").and_then(Value::as_array).into_iter().flatten() {
            let Some(txid) = row
                .get("txid")
                .and_then(Value::as_str)
                .and_then(|v| hex::decode(v).ok())
                .and_then(|v| v.try_into().ok())
            else {
                continue;
            };
            // Still on chain, so it must not be retracted below even while it is too shallow to credit.
            seen_txids.insert(txid);
            let Some(daa) = row.get("daaScore").and_then(Value::as_u64) else { continue };
            if tip_daa.saturating_sub(daa) < 10 {
                continue;
            }
            // Per output, as for settled rows below: a near-tip row that put a two-invoice
            // payment on one address would keep it there (the dedupe is per transaction and
            // invoice), and the settled row could only add the other invoice's part.
            let Some(parts) = row_payments(row) else { continue };
            for (raw, amount) in parts {
                if amount == 0 {
                    continue;
                }
                if let Ok(Some(event)) = gateway.observe_payment(raw, txid, amount, daa, daa, tip_daa, paid_at(row)) {
                    events.push(event);
                }
            }
        }
        for row in body.get("rows").and_then(Value::as_array).into_iter().flatten() {
            if row.get("kind").and_then(Value::as_str) != Some("received") {
                continue;
            }
            let Some(txid) = row.get("txid").and_then(Value::as_str).and_then(|v| hex::decode(v).ok()).and_then(|v| v.try_into().ok())
            else {
                continue;
            };
            // The row is on chain, so record it for reconciliation even if it cannot be attributed
            // below — otherwise this cycle would retract a payment that never went away.
            seen_txids.insert(txid);
            // A missing or non-numeric score must SKIP the row, never default to 0: at 0 the depth
            // test `tip - 0 >= required` is trivially true and the payment confirms instantly.
            // walletd emits this as a u64 today, but it already serialises other amounts as
            // strings for JS precision (`amountSompiExact`), so one such change here would
            // silently confirm every invoice. Fail closed, exactly as the tip fetch does.
            let Some(daa) = row.get("daaScore").and_then(Value::as_u64) else {
                eprintln!("gateway: history row {} has no numeric daaScore; skipping", hex::encode(txid));
                continue;
            };
            let Some(parts) = row_payments(row) else {
                eprintln!("gateway: history row {} cannot be attributed (credits do not add up to the row); not credited", hex::encode(txid));
                continue;
            };
            for (raw, amount) in parts {
                // A zero-value record would burn the dedupe slot for the real payment.
                if amount == 0 {
                    continue;
                }
                if let Ok(Some(event)) = gateway.observe_payment(raw, txid, amount, daa, daa, tip_daa, paid_at(row)) {
                    events.push(event);
                }
            }
        }
        // Withdraw shallow payments the chain no longer shows (reorg / double-spend) BEFORE
        // re-evaluating, so `advance` recomputes against corrected totals rather than a credit
        // that has gone away.
        // Only judge absence against a complete view: while walletd rescans or reloads, its
        // history is empty or partial with a 200 and would reverse real payments.
        // A failed pending-receipts read is an incomplete view too: payments credited from it
        // would look absent and be reversed.
        if wallet_synced && !pending_body.is_null() {
            for event in gateway.retract_absent_shallow(&seen_txids, tip_daa, now()) {
                events.push(event);
            }
        }
        // Re-evaluate open invoices against the current tip so Paid -> Confirmed
        // fires as depth accrues, and unpaid invoices expire.
        for event in gateway.advance(now(), tip_daa) {
            events.push(event);
        }
        persist(&state.config.state_file, &gateway.snapshot())?;
    }
    // In order, off the poll loop: a slow or dead endpoint must not stall payment detection.
    if !events.is_empty() {
        let state = state.clone();
        tokio::spawn(async move {
            for event in events {
                deliver_webhook(&state, &event).await;
            }
        });
    }
    Ok((tip_daa, wallet_synced))
}

/// Delivered until the endpoint answers 2xx, a few times over about 20 minutes. Sent once and
/// forgotten, one failed request (a deploy, a restart) left a paid order unpaid for good.
/// Each attempt is signed afresh: receivers bound the signature's age.
async fn deliver_webhook(state: &AppState, event: &WebhookEvent) {
    let Some(url) = state.config.webhook_url.as_ref() else { return };
    let Ok(body) = serde_json::to_vec(event) else { return };
    for (attempt, wait) in [0u64, 5, 30, 120, 600, 600].into_iter().enumerate() {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        let signature = sign_webhook(state.config.webhook_secret.as_bytes(), now(), &body);
        match state.http.post(url).header("content-type", "application/json").header("zkas-signature", signature).body(body.clone()).send().await {
            Ok(response) if response.status().is_success() => return,
            Ok(response) => eprintln!("gateway webhook {} attempt {}: {}", event.id, attempt + 1, response.status()),
            Err(error) => eprintln!("gateway webhook {} attempt {}: {error}", event.id, attempt + 1),
        }
    }
    eprintln!("gateway webhook {} for invoice {} NOT delivered; the merchant must read the invoice", event.id, event.invoice.id);
}

fn config() -> Result<Config, String> {
    let required = |name: &str| env::var(name).map_err(|_| format!("missing {name}"));
    let fvk: [u8; 96] = hex::decode(required("ZKAS_GATEWAY_FVK")?)
        .map_err(|_| "ZKAS_GATEWAY_FVK is not hex")?
        .try_into()
        .map_err(|_| "ZKAS_GATEWAY_FVK must be 96 bytes")?;
    Ok(Config {
        listen: env::var("ZKAS_GATEWAY_LISTEN").unwrap_or_else(|_| "127.0.0.1:8510".into()).parse().map_err(|_| "invalid listen")?,
        public_url: required("ZKAS_GATEWAY_PUBLIC_URL")?,
        api_key: required("ZKAS_GATEWAY_API_KEY")?,
        fvk,
        // Addresses carry the network; a devnet gateway handing out `zkas:` addresses would
        // describe payments no devnet wallet can make.
        prefix: match env::var("ZKAS_GATEWAY_NETWORK").as_deref().unwrap_or("mainnet") {
            "mainnet" => Prefix::Mainnet,
            "testnet" => Prefix::Testnet,
            "simnet" => Prefix::Simnet,
            "devnet" => Prefix::Devnet,
            other => return Err(format!("ZKAS_GATEWAY_NETWORK must be mainnet, testnet, simnet or devnet, not {other}")),
        },
        state_file: env::var("ZKAS_GATEWAY_STATE").unwrap_or_else(|_| "zkas-gateway.json".into()).into(),
        walletd_url: env::var("ZKAS_WALLETD_URL").unwrap_or_else(|_| "http://127.0.0.1:8501".into()),
        wallet_token: required("ZKAS_WALLET_TOKEN")?,
        webhook_url: env::var("ZKAS_GATEWAY_WEBHOOK_URL").ok(),
        webhook_secret: required("ZKAS_GATEWAY_WEBHOOK_SECRET")?,
    })
}

/// Whether the watched wallet has ever received a payment. Retries while walletd starts, so a
/// gateway started beside it does not decide on an empty answer.
async fn wallet_has_receipts(http: &reqwest::Client, config: &Config) -> Result<bool, String> {
    let mut last = String::new();
    for _ in 0..40 {
        let response = http
            .get(format!("{}/api/wallet/history?limit=5000", config.walletd_url.trim_end_matches('/')))
            .header("x-wallet-token", &config.wallet_token)
            .send()
            .await;
        match response {
            Ok(r) if r.status().is_success() => {
                let body: Value = r.json().await.map_err(|e| e.to_string())?;
                let rows = body.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
                let total = body.get("total").and_then(Value::as_u64).unwrap_or(rows.len() as u64);
                return Ok(total > 0 && (rows.is_empty() || rows.iter().any(|r| r.get("kind").and_then(Value::as_str) == Some("received"))));
            }
            Ok(r) => last = format!("walletd history returned {}", r.status()),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    Err(format!("walletd did not answer: {last}"))
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let config = config()?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|error| error.to_string())?;
    // Without its state the gateway starts handing out addresses from index 1 again, and a
    // payment to an address an earlier invoice was given (a late payer, a saved QR code) would be
    // credited to whichever new invoice now holds it. A wallet that has already been paid means
    // the state existed: restore it from backup instead of starting empty.
    if !Path::new(&config.state_file).exists() && env::var("ZKAS_GATEWAY_ALLOW_EMPTY_STATE").as_deref() != Ok("1") {
        if wallet_has_receipts(&http, &config).await? {
            return Err(format!(
                "no gateway state at {} but the watched wallet has already received payments: restore the \
                 state file from backup (starting empty would re-issue old invoice addresses). Set \
                 ZKAS_GATEWAY_ALLOW_EMPTY_STATE=1 only if no invoice was ever issued for this wallet.",
                config.state_file.display()
            ));
        }
    }
    let gateway = match fs::read(&config.state_file) {
        Ok(bytes) => Gateway::restore(
            &config.fvk,
            config.prefix,
            &config.public_url,
            serde_json::from_slice(&bytes).map_err(|error| format!("bad gateway state: {error}"))?,
        )
        .map_err(|error| error.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Gateway::new(&config.fvk, config.prefix, &config.public_url).map_err(|error| error.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };
    let state = AppState {
        config: config.clone(),
        gateway: Arc::new(Mutex::new(gateway)),
        http,
        chain: Arc::new(Mutex::new(ChainView::default())),
    };
    tokio::spawn(observer(state.clone()));
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/v1/status", get(status))
        .route("/api/v1/invoices", post(create_invoice).get(list_invoices))
        .route("/api/v1/invoices/query", post(query_invoices))
        .route("/api/v1/invoices/:id", get(get_invoice))
        .route("/checkout/:id", get(checkout))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(config.listen).await.map_err(|error| error.to_string())?;
    println!("ZKas gateway listening on {}", config.listen);
    axum::serve(listener, app).await.map_err(|error| error.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use kaspa_addresses::Version;

    fn addr(b: u8) -> String {
        String::from(&Address::new(Prefix::Mainnet, Version::ShieldedOrchard, &[b; 43]))
    }

    /// The merchant view is what the BTCPay plugin settles from: amounts as strings (they exceed
    /// 2^53), txids as hex, depth inputs as numbers. The public view must not carry payments.
    #[test]
    fn the_merchant_view_carries_payments_and_the_public_view_does_not() {
        let fvk = {
            let sk = Option::<orchard::keys::SpendingKey>::from(orchard::keys::SpendingKey::from_bytes([7; 32])).unwrap();
            orchard::keys::FullViewingKey::from(&sk).to_bytes()
        };
        let mut gateway = Gateway::new(&fvk, Prefix::Devnet, "http://127.0.0.1:1").unwrap();
        let invoice = gateway
            .create_invoice(CreateInvoice {
                order_id: "o".into(),
                amount_sompi: 9_007_199_254_740_993,
                now: 1_000,
                expires_in: 900,
                required_blue_score: 60,
                redirect_url: None,
                metadata: HashMap::new(),
                idempotency_key: None,
            })
            .unwrap();
        assert!(invoice.address.starts_with("zkasdev:"));
        let raw = <[u8; 43]>::try_from(Address::try_from(invoice.address.as_str()).unwrap().payload.as_slice()).unwrap();
        gateway.observe_payment(raw, [0xab; 32], 9_007_199_254_740_993, 500, 500, 500, 1_100).unwrap();
        let invoice = gateway.invoice(&invoice.id).unwrap();
        let full = invoice_full_json(invoice);
        assert_eq!(full["requiredBlueScore"], 60);
        assert_eq!(full["payments"][0]["transactionId"], hex::encode([0xab; 32]));
        assert_eq!(full["payments"][0]["amountSompi"], "9007199254740993");
        assert_eq!(full["payments"][0]["daaScore"], 500);
        assert!(invoice_json(invoice).get("payments").is_none());
    }

    #[test]
    fn one_transaction_paying_two_invoices_credits_each_its_own_part() {
        let row = json!({
            "amountSompiExact": "5000", "recipient": null,
            "credits": [
                {"recipient": addr(1), "amountSompiExact": "1000"},
                {"recipient": addr(2), "amountSompiExact": "3000"},
                {"recipient": addr(1), "amountSompiExact": "1000"},
            ]
        });
        assert_eq!(row_payments(&row), Some(vec![([1; 43], 2000), ([2; 43], 3000)]));
        // The old reading: the first address got the whole 5000.
        let legacy = json!({ "amountSompiExact": "5000", "recipient": addr(1), "credits": [] });
        assert_eq!(row_payments(&legacy), Some(vec![([1; 43], 5000)]));
        // Parts that do not add up to the row, or a part without an address: not credited.
        let short = json!({ "amountSompiExact": "5000", "credits": [{"recipient": addr(1), "amountSompiExact": "1000"}] });
        assert_eq!(row_payments(&short), None);
        let blind = json!({ "amountSompiExact": "1000", "credits": [{"amountSompiExact": "1000"}] });
        assert_eq!(row_payments(&blind), None);
        // No breakdown and no address: nothing to credit.
        assert_eq!(row_payments(&json!({ "amountSompiExact": "1000", "recipient": null })), None);
    }
}
