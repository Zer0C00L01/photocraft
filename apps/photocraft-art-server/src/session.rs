use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use crate::svg_edit::{EditOp, EditState};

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

    /// Create a new session, evicting expired sessions first and enforcing `max_sessions`.
    pub async fn create(&self, params: CreateSessionParams) -> Result<(String, DateTime<Utc>, u64), &'static str> {
        self.evict_expired().await;

        let mut map = self.sessions.write().await;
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
