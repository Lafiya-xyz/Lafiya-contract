use hmac::{Hmac, Mac};
use sha2::Sha256;
use sqlx::PgPool;
use std::time::Duration;
use crate::store::Delivery;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct WebhookConfig { pub endpoint: String, pub secret: Vec<u8>, pub max_attempts: i32, pub base_backoff: Duration, pub max_backoff: Duration, pub timeout: Duration, pub batch_size: i64 }
impl WebhookConfig { pub fn backoff_for(&self, attempt: i32) -> Duration { (self.base_backoff * 2u32.saturating_pow(attempt.saturating_sub(1) as u32)).min(self.max_backoff) } }
#[derive(Debug, thiserror::Error)]
pub enum WebhookError { #[error("database: {0}")] Db(#[from] sqlx::Error), #[error("delivery: {0}")] Delivery(String) }
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError { #[error("retryable: {0}")] Retryable(String), #[error("exhausted: {0}")] Exhausted(String) }
impl WebhookError { pub fn is_fatal(&self) -> bool { matches!(self, Self::Db(_)) } }

pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key");
    mac.update(timestamp.to_string().as_bytes()); mac.update(b"."); mac.update(body);
    format!("t={timestamp},v1={}", hex::encode(mac.finalize().into_bytes()))
}
pub async fn post_signed(config: &WebhookConfig, event_id: &str, body: &[u8]) -> Result<(), String> {
    let timestamp = chrono::Utc::now().timestamp();
    let response = reqwest::Client::new().post(&config.endpoint).timeout(config.timeout)
        .header("X-Lafiya-Event-Id", event_id).header("X-Lafiya-Signature", signature(&config.secret, timestamp, body))
        .header("X-Lafiya-Delivery-Attempt", "1").body(body.to_vec()).send().await.map_err(|e| e.to_string())?;
    if response.status().is_success() { Ok(()) } else { Err(format!("HTTP {}", response.status())) }
}
pub async fn claim_due(pool: &PgPool, limit: i64) -> Result<Vec<Delivery>, WebhookError> {
    Ok(sqlx::query_as::<_, Delivery>("SELECT id, subscription_id, event_id, url, secret, attempts FROM webhook_deliveries WHERE status='pending' AND next_attempt_at <= now() ORDER BY id FOR UPDATE SKIP LOCKED LIMIT $1").bind(limit).fetch_all(pool).await?)
}
pub async fn deliver(pool: &PgPool, delivery: &Delivery, config: &WebhookConfig) -> Result<(), DeliveryError> {
    let mut c = config.clone(); c.endpoint = delivery.url.clone(); c.secret = delivery.secret.as_bytes().to_vec();
    post_signed(&c, &delivery.event_id, b"{}").await.map_err(|e| if delivery.attempts + 1 >= config.max_attempts { DeliveryError::Exhausted(e) } else { DeliveryError::Retryable(e) })
}
pub async fn schedule_retry(pool: &PgPool, delivery: &Delivery, config: &WebhookConfig) -> Result<(), WebhookError> { sqlx::query("UPDATE webhook_deliveries SET attempts=attempts+1,next_attempt_at=now()+($2::bigint * interval '1 second') WHERE id=$1").bind(delivery.id).bind(config.backoff_for(delivery.attempts+1).as_secs() as i64).execute(pool).await?; Ok(()) }
pub async fn dead_letter(pool: &PgPool, delivery: &Delivery, error: &str) -> Result<(), WebhookError> { sqlx::query("UPDATE webhook_deliveries SET status='dead_letter',last_error=$2 WHERE id=$1").bind(delivery.id).bind(error).execute(pool).await?; Ok(()) }
