use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::svg_edit::{EditOp, EditState};

/// Maximum concurrent active editing sessions kept per `customer_session_id`.
/// When a customer opens a new design or refreshes rapidly, their oldest
/// session(s) are evicted first so they never leak capacity or hit 503.
pub const MAX_SESSIONS_PER_CUSTOMER: usize = 4;

/// An active customer editing session held in server memory.
#[derive(Debug)]
pub struct ArtSession {
    pub id: String,
    pub design_id: String,
    pub editable_id: Option<String>,
    pub customer_session_id: String,
    pub base_svg: String,
    pub slots: Value,
    pub print_width_in: f32,
    pub print_height_in: f32,
    pub edit_state: EditState,
    pub last_touched: Instant,
    pub expires_at: DateTime<Utc>,
}

impl ArtSession {
    pub fn touch(&mut self, ttl: Duration) {
        self.last_touched = Instant::now();
        let ttl_chrono = chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(1800));
        self.expires_at = Utc::now() + ttl_chrono;
    }

    pub fn is_expired(&self, ttl: Duration) -> bool {
        self.last_touched.elapsed() >= ttl || Utc::now() >= self.expires_at
    }
}

pub struct CreateSessionParams {
    pub design_id: String,
    pub editable_id: Option<String>,
    pub customer_session_id: String,
    pub base_svg: String,
    pub slots: Value,
    pub initial_ops: Vec<EditOp>,
    pub print_width_in: f32,
    pub print_height_in: f32,
}

/// Bounded in-memory store for active editing sessions with idle TTL eviction.
pub struct SessionStore {
    sessions: RwLock<HashMap<String, Arc<Mutex<ArtSession>>>>,
    max_sessions: usize,
    ttl: Duration,
}

impl SessionStore {
    pub fn new(max_sessions: usize, ttl: Duration) -> Self {
        Self { sessions: RwLock::new(HashMap::new()), max_sessions: max_sessions.max(1), ttl }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Create a new session, evicting expired sessions first, capping per-customer
    /// sessions by evicting that customer's oldest session(s), and enforcing `max_sessions`.
    pub async fn create(&self, params: CreateSessionParams) -> Result<(String, DateTime<Utc>, u64), &'static str> {
        self.evict_expired().await;

        let mut map = self.sessions.write().await;

        // Gather active sessions owned by this same customer so rapid refreshes
        // or design switches evict their own oldest session(s) instead of leaking.
        let mut same_customer: Vec<(String, Instant)> = Vec::new();
        for (sid, sess) in map.iter() {
            let guard = sess.lock().await;
            if guard.customer_session_id == params.customer_session_id {
                same_customer.push((sid.clone(), guard.last_touched));
            }
        }
        same_customer.sort_by_key(|(_, touched)| *touched);

        let per_customer_cap = MAX_SESSIONS_PER_CUSTOMER.min(self.max_sessions);
        let mut evicted_count = 0usize;
        if same_customer.len() >= per_customer_cap {
            let to_evict = same_customer.len() - per_customer_cap + 1;
            for (sid, _) in same_customer.iter().take(to_evict) {
                map.remove(sid);
                evicted_count += 1;
            }
        }

        // If the global store is still full and this customer has another older session,
        // evict one more of their own sessions to make room.
        if map.len() >= self.max_sessions
            && let Some((sid, _)) = same_customer.get(evicted_count)
        {
            map.remove(sid);
        }

        if map.len() >= self.max_sessions {
            return Err("maximum concurrent sessions reached");
        }

        let id = Uuid::new_v4().to_string();
        let ttl_chrono = chrono::Duration::from_std(self.ttl).unwrap_or_else(|_| chrono::Duration::seconds(1800));
        let expires_at = Utc::now() + ttl_chrono;
        let edit_state = EditState::new(params.initial_ops);
        let revision = edit_state.revision();

        let session = ArtSession {
            id: id.clone(),
            design_id: params.design_id,
            editable_id: params.editable_id,
            customer_session_id: params.customer_session_id,
            base_svg: params.base_svg,
            slots: params.slots,
            print_width_in: params.print_width_in,
            print_height_in: params.print_height_in,
            edit_state,
            last_touched: Instant::now(),
            expires_at,
        };

        map.insert(id.clone(), Arc::new(Mutex::new(session)));
        Ok((id, expires_at, revision))
    }

    pub async fn get(&self, session_id: &str) -> Option<Arc<Mutex<ArtSession>>> {
        let map = self.sessions.read().await;
        map.get(session_id).cloned()
    }

    pub async fn active_count(&self) -> usize {
        self.sessions.read().await.len()
    }

    pub async fn evict_expired(&self) -> usize {
        let candidates: Vec<(String, Arc<Mutex<ArtSession>>)> = {
            let map = self.sessions.read().await;
            map.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect()
        };

        let mut expired_ids = Vec::new();
        for (id, sess) in candidates {
            let guard = sess.lock().await;
            if guard.is_expired(self.ttl) {
                expired_ids.push(id);
            }
        }

        if expired_ids.is_empty() {
            return 0;
        }

        let mut map = self.sessions.write().await;
        let mut removed = 0usize;
        for id in expired_ids {
            if map.remove(&id).is_some() {
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params(customer_id: &str) -> CreateSessionParams {
        CreateSessionParams {
            design_id: "design-1".to_string(),
            editable_id: Some("editable-1".to_string()),
            customer_session_id: customer_id.to_string(),
            base_svg: "<svg></svg>".to_string(),
            slots: serde_json::json!([]),
            initial_ops: Vec::new(),
            print_width_in: 12.0,
            print_height_in: 14.0,
        }
    }

    #[tokio::test]
    async fn same_customer_evicts_oldest_and_never_hits_503() {
        let store = SessionStore::new(16, Duration::from_secs(600));
        let mut created = Vec::new();
        for _ in 0..10 {
            let (id, _, _) = store.create(sample_params("anon:cust-a")).await.expect("must not hit capacity");
            created.push(id);
        }

        assert_eq!(store.active_count().await, MAX_SESSIONS_PER_CUSTOMER);
        // Oldest 6 sessions evicted, newest 4 retained.
        for old_id in &created[..6] {
            assert!(store.get(old_id).await.is_none());
        }
        for recent_id in &created[6..] {
            assert!(store.get(recent_id).await.is_some());
        }
    }

    #[tokio::test]
    async fn different_customers_still_respect_max_sessions() {
        let store = SessionStore::new(1, Duration::from_secs(600));
        store.create(sample_params("anon:cust-a")).await.expect("first customer succeeds");
        let err = store.create(sample_params("anon:cust-b")).await.expect_err("second customer blocked");
        assert_eq!(err, "maximum concurrent sessions reached");
    }
}
