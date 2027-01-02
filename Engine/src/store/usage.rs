//! Token usage tracking and persistence across sessions and time periods.
//!
//! Stores every usage update (tok_in, tok_out, cache_in, context_used, cost)
//! with timestamp and session reference, allowing aggregation by:
//! - session (realtime)
//! - hour
//! - day
//! - week
//! - month
//! - year
//! - all-time

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{now_ms, Db};
use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpricedModel {
    pub model: String,
    pub requests: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    /// Measured requests that have no price yet: their model had none when
    /// they ran and has none now.
    pub unpriced_calls: u64,
    /// Distinct `provider:model` identifiers with at least one unpriced call in
    /// this session, in first-seen order.
    #[serde(default)]
    pub unpriced_models: Vec<String>,
    /// Distinct `provider:model` identifiers paired with their unpriced request
    /// counts, in first-seen order.
    #[serde(default)]
    pub unpriced_model_counts: Vec<UnpricedModel>,
    /// Measured requests with a price — charged when they ran, or priced
    /// since by their model's current rates.
    #[serde(default)]
    pub priced_calls: u64,
    pub used: u64,
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    #[serde(default)]
    pub cache_write: u64,
    pub spend: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Hour,
    Day,
    Week,
    Month,
    Year,
    AllTime,
}

impl Period {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hour" | "1h" => Some(Self::Hour),
            "day" | "today" | "24h" | "1d" => Some(Self::Day),
            "week" | "7d" => Some(Self::Week),
            "month" | "30d" => Some(Self::Month),
            "year" | "365d" => Some(Self::Year),
            "all" | "all-time" | "alltime" => Some(Self::AllTime),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
            Self::AllTime => "all",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::AllTime => Self::Hour,
            Self::Hour => Self::Day,
            Self::Day => Self::Week,
            Self::Week => Self::Month,
            Self::Month => Self::Year,
            Self::Year => Self::AllTime,
        }
    }

    pub fn since_ms(self, now: i64) -> i64 {
        match self {
            Self::Hour => now.saturating_sub(3_600_000),
            Self::Day => now.saturating_sub(86_400_000),
            Self::Week => now.saturating_sub(7 * 86_400_000),
            Self::Month => now.saturating_sub(30 * 86_400_000),
            Self::Year => now.saturating_sub(365 * 86_400_000),
            Self::AllTime => 0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggregateUsage {
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    #[serde(default)]
    pub cache_write: u64,
    pub spend: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleUsageRow {
    pub role: String,
    pub calls: u64,
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    pub cache_write: u64,
    pub spend: f64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
    #[serde(default)]
    pub agent_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub role: String,
    pub provider: String,
    pub model: String,
    pub calls: u64,
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    pub cache_write: u64,
    pub spend: f64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
    /// Model configured by a currently open session host/window.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectUsageRow {
    pub project: String,
    pub sessions: u64,
    pub calls: u64,
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    pub cache_write: u64,
    pub spend: f64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
    /// Project has at least one currently open session.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionUsageRow {
    pub session_id: i64,
    pub project: String,
    pub title: String,
    pub updated_at: i64,
    pub calls: u64,
    pub tok_in: u64,
    pub tok_out: u64,
    pub cache_in: u64,
    pub cache_write: u64,
    pub spend: f64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
    /// Session host/window is currently open.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveSessionRow {
    pub session_id: i64,
    pub project: String,
    pub title: String,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUsageReport {
    pub session_id: i64,
    pub project: String,
    pub title: String,
    pub mode: String,
    pub roles: Vec<RoleUsageRow>,
    pub combined: RoleUsageRow,
    pub orchestrator_models: Vec<ModelUsageRow>,
    pub sub_agent_models: Vec<ModelUsageRow>,
    pub auxiliary_models: Vec<ModelUsageRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalUsageReport {
    pub period: String,
    pub sessions_count: u64,
    pub projects_count: u64,
    #[serde(default)]
    pub active_count: u64,
    #[serde(default)]
    pub active_sessions: Vec<ActiveSessionRow>,
    pub roles: Vec<RoleUsageRow>,
    pub combined: RoleUsageRow,
    pub projects: Vec<ProjectUsageRow>,
    pub models: Vec<ModelUsageRow>,
    pub sessions: Vec<SessionUsageRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnUsage {
    pub turn: i64,
    pub tok_in: u64,
    pub tok_out: u64,
    #[serde(default)]
    pub cache_in: u64,
    #[serde(default)]
    pub cache_write: u64,
    pub completed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchUsageRow {
    pub turn: i64,
    pub timestamp: i64,
    pub tok_in: i64,
    pub tok_out: i64,
    pub cache_in: i64,
    pub context_used: i64,
    pub cost: f64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_usage_role")]
    pub role: String,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub cost_known: bool,
    #[serde(default)]
    pub estimated_in: i64,
}

fn default_usage_role() -> String {
    "agent".to_string()
}

#[derive(Default, Clone)]
struct GlobalUsageAccum {
    by_role: std::collections::BTreeMap<String, RoleUsageRow>,
    by_model: std::collections::BTreeMap<(String, String, String), ModelUsageRow>,
    by_session: std::collections::HashMap<i64, SessionUsageRow>,
    by_project:
        std::collections::BTreeMap<String, (ProjectUsageRow, std::collections::HashSet<i64>)>,
    combined: RoleUsageRow,
}

impl GlobalUsageAccum {
    fn new() -> Self {
        Self {
            combined: RoleUsageRow {
                role: "combined".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        session_id: i64,
        role: &str,
        provider: &str,
        model: &str,
        calls: u64,
        tok_in: u64,
        tok_out: u64,
        cache_in: u64,
        cache_write: u64,
        spend: f64,
        priced: u64,
        unpriced: u64,
        session_meta: &std::collections::HashMap<i64, (String, String, i64)>,
    ) {
        let (project, title, updated_at) = session_meta
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| ("<deleted>".into(), String::new(), 0));

        let r_entry = self
            .by_role
            .entry(role.to_string())
            .or_insert_with(|| RoleUsageRow {
                role: role.to_string(),
                ..Default::default()
            });
        r_entry.calls = r_entry.calls.saturating_add(calls);
        r_entry.tok_in = r_entry.tok_in.saturating_add(tok_in);
        r_entry.tok_out = r_entry.tok_out.saturating_add(tok_out);
        r_entry.cache_in = r_entry.cache_in.saturating_add(cache_in);
        r_entry.cache_write = r_entry.cache_write.saturating_add(cache_write);
        r_entry.spend += spend;
        r_entry.priced_calls = r_entry.priced_calls.saturating_add(priced);
        r_entry.unpriced_calls = r_entry.unpriced_calls.saturating_add(unpriced);

        let m_entry = self
            .by_model
            .entry((role.to_string(), provider.to_string(), model.to_string()))
            .or_insert_with(|| ModelUsageRow {
                role: role.to_string(),
                provider: provider.to_string(),
                model: model.to_string(),
                ..Default::default()
            });
        m_entry.calls = m_entry.calls.saturating_add(calls);
        m_entry.tok_in = m_entry.tok_in.saturating_add(tok_in);
        m_entry.tok_out = m_entry.tok_out.saturating_add(tok_out);
        m_entry.cache_in = m_entry.cache_in.saturating_add(cache_in);
        m_entry.cache_write = m_entry.cache_write.saturating_add(cache_write);
        m_entry.spend += spend;
        m_entry.priced_calls = m_entry.priced_calls.saturating_add(priced);
        m_entry.unpriced_calls = m_entry.unpriced_calls.saturating_add(unpriced);

        let s_entry = self
            .by_session
            .entry(session_id)
            .or_insert_with(|| SessionUsageRow {
                session_id,
                project: project.clone(),
                title: title.clone(),
                updated_at,
                ..Default::default()
            });
        s_entry.calls = s_entry.calls.saturating_add(calls);
        s_entry.tok_in = s_entry.tok_in.saturating_add(tok_in);
        s_entry.tok_out = s_entry.tok_out.saturating_add(tok_out);
        s_entry.cache_in = s_entry.cache_in.saturating_add(cache_in);
        s_entry.cache_write = s_entry.cache_write.saturating_add(cache_write);
        s_entry.spend += spend;
        s_entry.priced_calls = s_entry.priced_calls.saturating_add(priced);
        s_entry.unpriced_calls = s_entry.unpriced_calls.saturating_add(unpriced);

        let (p_entry, p_sessions) = self.by_project.entry(project.clone()).or_insert_with(|| {
            (
                ProjectUsageRow {
                    project: project.clone(),
                    ..Default::default()
                },
                std::collections::HashSet::new(),
            )
        });
        p_sessions.insert(session_id);
        p_entry.calls = p_entry.calls.saturating_add(calls);
        p_entry.tok_in = p_entry.tok_in.saturating_add(tok_in);
        p_entry.tok_out = p_entry.tok_out.saturating_add(tok_out);
        p_entry.cache_in = p_entry.cache_in.saturating_add(cache_in);
        p_entry.cache_write = p_entry.cache_write.saturating_add(cache_write);
        p_entry.spend += spend;
        p_entry.priced_calls = p_entry.priced_calls.saturating_add(priced);
        p_entry.unpriced_calls = p_entry.unpriced_calls.saturating_add(unpriced);

        self.combined.calls = self.combined.calls.saturating_add(calls);
        self.combined.tok_in = self.combined.tok_in.saturating_add(tok_in);
        self.combined.tok_out = self.combined.tok_out.saturating_add(tok_out);
        self.combined.cache_in = self.combined.cache_in.saturating_add(cache_in);
        self.combined.cache_write = self.combined.cache_write.saturating_add(cache_write);
        self.combined.spend += spend;
        self.combined.priced_calls = self.combined.priced_calls.saturating_add(priced);
        self.combined.unpriced_calls = self.combined.unpriced_calls.saturating_add(unpriced);
    }
}

pub(crate) struct GlobalUsageCache {
    last_id: i64,
    last_count: i64,
    session_meta: std::collections::HashMap<i64, (String, String, i64)>,
    acc: GlobalUsageAccum,
}

impl GlobalUsageCache {
    fn report(&self, period: Period) -> GlobalUsageReport {
        build_global_report(period, &self.acc)
    }
}

fn load_session_meta(
    conn: &rusqlite::Connection,
) -> Result<std::collections::HashMap<i64, (String, String, i64)>> {
    let mut session_meta = std::collections::HashMap::new();
    let mut s_stmt = conn.prepare_cached("SELECT id, project, title, updated_at FROM sessions")?;
    let s_rows = s_stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in s_rows {
        let (id, project, title, updated_at) = row?;
        session_meta.insert(id, (project, title, updated_at));
    }
    Ok(session_meta)
}

fn json_field_u64(details: &str, key: &str) -> Option<u64> {
    let idx = details.find(key)?;
    let rest = details[idx + key.len()..].trim_start();
    if rest.starts_with("null") {
        return None;
    }
    let end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

fn json_field_true(details: &str, key: &str) -> bool {
    details
        .find(key)
        .is_some_and(|idx| details[idx + key.len()..].trim_start().starts_with("true"))
}

fn fast_cache_write(details: &str) -> u64 {
    if let Some(cw) = json_field_u64(details, "\"cache_write\":") {
        return cw;
    }
    json_field_u64(details, "\"cache_write_5m\":")
        .unwrap_or(0)
        .saturating_add(json_field_u64(details, "\"cache_write_1h\":").unwrap_or(0))
}

/// Fast path for `cost_known` rows: only reads the two JSON fields the token
/// arithmetic needs instead of deserializing the whole provider-native payload.
fn fast_fresh_and_cache_write(raw_in: u64, cache_in: u64, details: Option<&str>) -> (u64, u64) {
    let cache_write = details.map(fast_cache_write).unwrap_or(0);
    let excludes = (cache_in > 0 || cache_write > 0)
        && details.is_some_and(|d| json_field_true(d, "\"input_excludes_cache\":"));
    let fresh_in = if excludes {
        raw_in
    } else {
        raw_in.saturating_sub(cache_in).saturating_sub(cache_write)
    };
    (fresh_in, cache_write)
}

#[allow(clippy::too_many_arguments)]
fn accumulate_usage_row(
    acc: &mut GlobalUsageAccum,
    session_id: i64,
    role: String,
    provider: String,
    model: String,
    raw_in: u64,
    tok_out: u64,
    cache_in: u64,
    cost: f64,
    cost_known: bool,
    details: Option<String>,
    session_meta: &std::collections::HashMap<i64, (String, String, i64)>,
    prices: &crate::settings::Prices,
) {
    let role = if role.trim().is_empty() {
        default_usage_role()
    } else {
        role
    };
    if cost_known {
        let (fresh_in, cache_write) =
            fast_fresh_and_cache_write(raw_in, cache_in, details.as_deref());
        acc.add(
            session_id,
            &role,
            &provider,
            &model,
            1,
            fresh_in,
            tok_out,
            cache_in,
            cache_write,
            cost,
            1,
            0,
            session_meta,
        );
    } else {
        let (fresh_in, cache_write, resolved_cost, measured) = Db::resolve_row_accounting(
            &provider,
            &model,
            raw_in,
            tok_out,
            cache_in,
            0.0,
            false,
            details.as_deref(),
            prices,
        );
        let (priced, unpriced) = match resolved_cost {
            Some(_) => (1, 0),
            None if measured => (0, 1),
            None => (0, 0),
        };
        acc.add(
            session_id,
            &role,
            &provider,
            &model,
            1,
            fresh_in,
            tok_out,
            cache_in,
            cache_write,
            resolved_cost.unwrap_or(0.0),
            priced,
            unpriced,
            session_meta,
        );
    }
}

fn build_global_report(period: Period, acc: &GlobalUsageAccum) -> GlobalUsageReport {
    let mut roles: Vec<RoleUsageRow> = acc.by_role.values().cloned().collect();
    roles.sort_by(|a, b| {
        Db::role_order(&a.role)
            .cmp(&Db::role_order(&b.role))
            .then_with(|| a.role.cmp(&b.role))
    });

    let mut models: Vec<ModelUsageRow> = acc.by_model.values().cloned().collect();
    models.sort_by(|a, b| {
        b.spend
            .total_cmp(&a.spend)
            .then_with(|| (b.tok_in + b.tok_out).cmp(&(a.tok_in + a.tok_out)))
            .then_with(|| Db::role_order(&a.role).cmp(&Db::role_order(&b.role)))
    });

    let mut projects: Vec<ProjectUsageRow> = acc
        .by_project
        .iter()
        .map(|(_, (row, sset))| {
            let mut row = row.clone();
            row.sessions = sset.len() as u64;
            row
        })
        .collect();
    projects.sort_by(|a, b| {
        b.spend
            .total_cmp(&a.spend)
            .then_with(|| (b.tok_in + b.tok_out).cmp(&(a.tok_in + a.tok_out)))
            .then_with(|| a.project.cmp(&b.project))
    });

    let mut sessions: Vec<SessionUsageRow> = acc.by_session.values().cloned().collect();
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.session_id.cmp(&a.session_id))
    });

    GlobalUsageReport {
        period: period.as_str().to_string(),
        sessions_count: sessions.len() as u64,
        projects_count: projects.len() as u64,
        active_count: 0,
        active_sessions: Vec::new(),
        roles,
        combined: acc.combined.clone(),
        projects,
        models,
        sessions,
    }
}

fn lock_is_held(path: &std::path::Path) -> bool {
    if !path.exists() {
        return false;
    }
    match crate::lock::exclusive(path, crate::lock::Wait::No) {
        Ok(lock) => {
            drop(lock);
            false
        }
        Err(_) => true,
    }
}

impl Db {
    /// Which sessions are currently open (a live host or attached window holds
    /// their lease/host lock) and the provider:model each is configured with.
    fn active_usage_marks(
        &self,
    ) -> (
        std::collections::HashSet<i64>,
        std::collections::HashSet<(String, String)>,
        Vec<ActiveSessionRow>,
    ) {
        use crate::store::run_files;
        let root = self.jsonl.root();
        let run = root.join("run");
        let mut candidates = std::collections::HashSet::new();
        if let Ok(entries) = std::fs::read_dir(&run) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("session_")
                    || !(name.ends_with(".lock") || name.ends_with(".Host.lock"))
                {
                    continue;
                }
                if let Some(id) = name
                    .strip_prefix("session_")
                    .and_then(|rest| rest.split('.').next())
                    .and_then(|id| id.parse::<i64>().ok())
                {
                    candidates.insert(id);
                }
            }
        }
        let mut active_ids = std::collections::HashSet::new();
        let mut active_models = std::collections::HashSet::new();
        let mut active_rows = Vec::new();
        for id in candidates {
            let held = lock_is_held(&run_files::lease(root, id))
                || lock_is_held(&run_files::host_lock(root, id));
            if !held {
                continue;
            }
            active_ids.insert(id);
            let mut model_key: Option<(String, String)> = None;
            let mut project = String::new();
            let mut title = String::new();
            let mut found_session = false;
            if let Ok(Some((row_project, row_title, settings))) = self
                .conn
                .query_row(
                    "SELECT project, COALESCE(title, ''), settings FROM sessions WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
            {
                found_session = true;
                project = row_project;
                title = row_title;
                if let Some(settings) = settings {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&settings) {
                        let provider = value.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                        let model = value.get("model").and_then(|v| v.as_str()).unwrap_or("");
                        if !provider.is_empty() && !model.is_empty() {
                            model_key = Some((provider.to_string(), model.to_string()));
                        }
                    }
                }
            }
            if model_key.is_none() {
                if let Ok(Some((provider, model))) = self
                    .conn
                    .query_row(
                        "SELECT COALESCE(provider, ''), COALESCE(model, '') FROM token_usage \
                         WHERE session_id = ?1 AND model IS NOT NULL AND model != '' \
                         ORDER BY id DESC LIMIT 1",
                        params![id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()
                {
                    if !provider.is_empty() && !model.is_empty() {
                        model_key = Some((provider, model));
                    }
                }
            }
            if let Some(key) = &model_key {
                active_models.insert(key.clone());
            }
            if found_session {
                let (provider, model) = model_key.unwrap_or_default();
                active_rows.push(ActiveSessionRow {
                    session_id: id,
                    project,
                    title,
                    provider,
                    model,
                });
            }
        }
        active_rows.sort_by_key(|row| std::cmp::Reverse(row.session_id));
        (active_ids, active_models, active_rows)
    }

    fn apply_active_marks(&self, report: &mut GlobalUsageReport) {
        let (ids, models, active_rows) = self.active_usage_marks();
        report.active_count = ids.len() as u64;
        report.active_sessions = active_rows;
        let mut active_projects = std::collections::HashSet::new();
        for session in &mut report.sessions {
            session.active = ids.contains(&session.session_id);
            if session.active {
                active_projects.insert(session.project.clone());
            }
        }
        for project in &mut report.projects {
            project.active = active_projects.contains(&project.project);
        }
        for model in &mut report.models {
            model.active = models.contains(&(model.provider.clone(), model.model.clone()));
        }
    }

    /// Record one measured request for every role, using the engine's price result.
    ///
    /// Only reported usage reaches accounting. The retired `estimated_in`
    /// column remains historical storage; new requests always leave it zero.
    #[allow(clippy::too_many_arguments)]
    pub fn record_usage_role(
        &self,
        session: i64,
        turn: i64,
        input: u64,
        output: u64,
        cached: u64,
        cost: Option<f64>,
        provider: &str,
        model: &str,
        role: &str,
        details: &crate::provider::UsageDetails,
    ) -> Result<()> {
        let written = details.cache_write_total();
        let total_input = if details.input_excludes_cache {
            input.saturating_add(cached).saturating_add(written)
        } else {
            input
        };
        if [input, output, cached, total_input]
            .into_iter()
            .any(|n| n > i64::MAX as u64)
            || (!details.input_excludes_cache && cached > input)
            || cost.is_some_and(|n| !n.is_finite() || n < 0.0)
        {
            return Err(crate::Error::invalid("invalid usage accounting values"));
        }
        crate::store::while_busy(|| {
            self.conn.execute("INSERT INTO token_usage (session_id,turn,timestamp,tok_in,tok_out,cache_in,context_used,cost,provider,model,role,details,cost_known,estimated_in) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![session,turn,now_ms(),input as i64,output as i64,cached as i64,if role=="agent"{total_input as i64}else{0},cost.unwrap_or(0.0),provider,model,role,serde_json::to_string(details)?,cost.is_some(),0i64])?;
            Ok(())
        })
    }

    /// Retrieve cumulative and latest token usage for a session, a request
    /// recorded without a price priced at `prices` where its model has one now.
    pub fn session_usage(
        &self,
        session_id: i64,
        prices: &crate::settings::Prices,
    ) -> Result<SessionUsage> {
        self.session_usage_before(session_id, None, prices)
    }

    /// Per-turn agent token totals completed before `before`, so a reopened or
    /// joining window reconstructs the exact per-turn metrics footer of each
    /// historical turn.
    pub fn turn_usage_before(
        &self,
        session_id: i64,
        before: Option<i64>,
    ) -> Result<Vec<TurnUsage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT turn, \
                    COALESCE(SUM(CASE WHEN COALESCE(CAST(json_extract(details,'$.input_excludes_cache') AS INTEGER),0)=1 THEN tok_in ELSE MAX(tok_in - cache_in - COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0)), 0) END), 0), \
                    COALESCE(SUM(tok_out), 0), COALESCE(SUM(cache_in), 0), \
                    COALESCE(SUM(COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0))), 0), \
                    COALESCE(MAX(timestamp), 0) \
             FROM token_usage \
             WHERE session_id = ?1 AND (?2 IS NULL OR turn < ?2) AND role = 'agent' \
             GROUP BY turn ORDER BY turn ASC",
        )?;
        let rows = stmt.query_map(params![session_id, before], |r| {
            Ok(TurnUsage {
                turn: r.get(0)?,
                tok_in: r.get::<_, i64>(1)?.max(0) as u64,
                tok_out: r.get::<_, i64>(2)?.max(0) as u64,
                cache_in: r.get::<_, i64>(3)?.max(0) as u64,
                cache_write: r.get::<_, i64>(4)?.max(0) as u64,
                completed_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// [`Db::session_usage`] as it stood before turn `before`: the rows of
    /// earlier turns only. A window that joins a running turn adds that turn's
    /// own requests from the events it replays, so the rows it has already
    /// written must not be counted a second time.
    ///
    /// A request that had no price when it ran is priced here, at its model's
    /// rates as they stand now (owner, 2026-10-23: a price filled in later
    /// prices the history it was missing from; a different model counts from
    /// its own requests). The row itself is never rewritten: a request priced
    /// when it ran keeps what it was charged, and one priced here follows its
    /// model's price until that is set.
    pub fn session_usage_before(
        &self,
        session_id: i64,
        before: Option<i64>,
        prices: &crate::settings::Prices,
    ) -> Result<SessionUsage> {
        let mut usage = SessionUsage::default();
        let last_row = self.conn.query_row(
            "SELECT context_used FROM token_usage WHERE session_id = ?1 AND (?2 IS NULL OR turn < ?2) AND role = 'agent' AND (details IS NULL OR json_extract(details,'$.input_known')=1) ORDER BY id DESC LIMIT 1",
            params![session_id, before],
            |r| Ok(r.get::<_, i64>(0)? as u64),
        ).optional()?;
        if let Some(context_used) = last_row {
            usage.used = context_used;
        }
        let agg_row = self.conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN COALESCE(CAST(json_extract(details,'$.input_excludes_cache') AS INTEGER),0)=1 THEN tok_in ELSE MAX(tok_in - cache_in - COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0)), 0) END), 0), \
                    COALESCE(SUM(tok_out), 0), COALESCE(SUM(cache_in), 0), \
                    COALESCE(SUM(COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0))), 0), \
                    COALESCE(SUM(cost), 0.0) FROM token_usage WHERE session_id = ?1 AND (?2 IS NULL OR turn < ?2)",
            params![session_id, before],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64, r.get::<_, f64>(4)?)),
        ).optional()?;
        if let Some((tok_in, tok_out, cache_in, cache_write, spend)) = agg_row {
            usage.tok_in = tok_in;
            usage.tok_out = tok_out;
            usage.cache_in = cache_in;
            usage.cache_write = cache_write;
            usage.spend = spend;
        }
        // What the sidebar calls "not priced" is a claim about Abyssal's own
        // accounting, so it must be about accounting: a request the provider
        // priced, or at least measured, that Abyssal could not put a price on.
        //
        // A request that never produced usage is a different fact — it failed,
        // was cancelled, or died mid-stream. Nothing was billed for it, so
        // counting it here would report a pricing gap where there was no
        // spending to price, and it would do so forever: the row is written
        // once and no later turn ever revises it, so a single early failure
        // would sit in the number for the life of the session.
        let mut unpriced = self.conn.prepare_cached(
            "SELECT provider, model, tok_in, tok_out, cache_in, details FROM token_usage \
             WHERE session_id=?1 AND (?2 IS NULL OR turn < ?2) AND cost_known=0 \
               AND (tok_in > 0 OR tok_out > 0 \
                    OR json_extract(details,'$.input_known')=1 \
                    OR json_extract(details,'$.output_known')=1)",
        )?;
        let rows = unpriced.query_map(params![session_id, before], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, i64>(2)? as u64,
                r.get::<_, i64>(3)? as u64,
                r.get::<_, i64>(4)? as u64,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (provider, model, input, output, cached, details) = row?;
            // Details that do not read are a request nobody can price now.
            let cost = details
                .as_deref()
                .and_then(|d| serde_json::from_str::<crate::provider::UsageDetails>(d).ok())
                .and_then(|d| {
                    let total = if d.input_excludes_cache {
                        input
                            .saturating_add(cached)
                            .saturating_add(d.cache_write_total())
                    } else {
                        input
                    };
                    prices.price_of(&provider, &model, total, output, cached, &d)
                });
            match cost {
                Some(cost) => {
                    usage.spend += cost;
                    usage.priced_calls += 1;
                }
                None => {
                    usage.unpriced_calls += 1;
                    let label = match (provider.trim(), model.trim()) {
                        ("", "") => String::new(),
                        ("", m) => m.to_string(),
                        (p, "") => p.to_string(),
                        (p, m) => format!("{p}:{m}"),
                    };
                    if !label.is_empty() {
                        if let Some(entry) = usage
                            .unpriced_model_counts
                            .iter_mut()
                            .find(|entry| entry.model == label)
                        {
                            entry.requests += 1;
                        } else {
                            usage.unpriced_models.push(label.clone());
                            usage.unpriced_model_counts.push(UnpricedModel {
                                model: label,
                                requests: 1,
                            });
                        }
                    }
                }
            }
        }
        usage.priced_calls += self.conn.query_row(
            "SELECT COUNT(*) FROM token_usage WHERE session_id=?1 AND (?2 IS NULL OR turn < ?2) AND cost_known=1",
            params![session_id, before],
            |r| r.get::<_, i64>(0),
        )? as u64;
        Ok(usage)
    }

    /// Aggregate token usage over a given time period (hour, day, week, month, year, all-time).
    /// `tok_in` reports fresh (non-cached) input tokens, separate from `cache_in` and `cache_write`.
    pub fn aggregate_usage(&self, period: Period) -> Result<AggregateUsage> {
        let since = period.since_ms(now_ms());
        let row = self.conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN COALESCE(CAST(json_extract(details,'$.input_excludes_cache') AS INTEGER),0)=1 THEN tok_in ELSE MAX(tok_in - cache_in - COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0)), 0) END), 0),                     COALESCE(SUM(tok_out), 0), COALESCE(SUM(cache_in), 0),                     COALESCE(SUM(COALESCE(CAST(json_extract(details,'$.cache_write') AS INTEGER), COALESCE(CAST(json_extract(details,'$.cache_write_5m') AS INTEGER),0)+COALESCE(CAST(json_extract(details,'$.cache_write_1h') AS INTEGER),0))), 0),                     COALESCE(SUM(cost), 0.0)              FROM token_usage WHERE timestamp >= ?1",
            params![since],
            |r| Ok(AggregateUsage {
                tok_in: r.get::<_, i64>(0)?.max(0) as u64,
                tok_out: r.get::<_, i64>(1)?.max(0) as u64,
                cache_in: r.get::<_, i64>(2)?.max(0) as u64,
                cache_write: r.get::<_, i64>(3)?.max(0) as u64,
                spend: r.get::<_, f64>(4)?,
            }),
        )?;
        Ok(row)
    }

    fn role_order(role: &str) -> usize {
        match role {
            "agent" => 0,
            "sub_agent" => 1,
            "compact" => 2,
            "sanitizer" => 3,
            "classifier" => 4,
            "title" => 5,
            _ => 6,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_row_accounting(
        provider: &str,
        model: &str,
        raw_in: u64,
        tok_out: u64,
        cache_in: u64,
        recorded_cost: f64,
        cost_known: bool,
        details_json: Option<&str>,
        prices: &crate::settings::Prices,
    ) -> (u64, u64, Option<f64>, bool) {
        let parsed = details_json
            .and_then(|d| serde_json::from_str::<crate::provider::UsageDetails>(d).ok());
        let cache_write = parsed.as_ref().map(|d| d.cache_write_total()).unwrap_or(0);
        let excludes = parsed.as_ref().is_some_and(|d| d.input_excludes_cache);
        let fresh_in = if excludes {
            raw_in
        } else {
            raw_in.saturating_sub(cache_in).saturating_sub(cache_write)
        };
        let measured = raw_in > 0
            || tok_out > 0
            || parsed
                .as_ref()
                .is_some_and(|d| d.input_known || d.output_known);
        if cost_known {
            return (fresh_in, cache_write, Some(recorded_cost), measured);
        }
        if !measured {
            return (fresh_in, cache_write, None, false);
        }
        let cost = parsed.as_ref().and_then(|d| {
            let total = if d.input_excludes_cache {
                raw_in.saturating_add(cache_in).saturating_add(cache_write)
            } else {
                raw_in
            };
            prices.price_of(provider, model, total, tok_out, cache_in, d)
        });
        (fresh_in, cache_write, cost, true)
    }

    /// Per-role token and spend totals for one session before `before` (strictly
    /// non-overlapping roles: `agent`, `sub_agent`, `compact`, `sanitizer`,
    /// `classifier`, `title`, plus any custom role).
    pub fn session_role_usage_before(
        &self,
        session_id: i64,
        before: Option<i64>,
        prices: &crate::settings::Prices,
    ) -> Result<Vec<RoleUsageRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT role, provider, model, tok_in, tok_out, cache_in, cost, cost_known, details              FROM token_usage WHERE session_id = ?1 AND (?2 IS NULL OR turn < ?2)",
        )?;
        let mut by_role: std::collections::BTreeMap<String, RoleUsageRow> =
            std::collections::BTreeMap::new();
        let rows = stmt.query_map(params![session_id, before], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?
                    .unwrap_or_else(default_usage_role),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, f64>(6)?,
                r.get::<_, i64>(7)? != 0,
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
        for row in rows {
            let (role, provider, model, raw_in, tok_out, cache_in, cost, cost_known, details) =
                row?;
            let role = if role.trim().is_empty() {
                default_usage_role()
            } else {
                role
            };
            let (fresh_in, cache_write, resolved_cost, measured) = Self::resolve_row_accounting(
                &provider,
                &model,
                raw_in,
                tok_out,
                cache_in,
                cost,
                cost_known,
                details.as_deref(),
                prices,
            );
            let entry = by_role.entry(role.clone()).or_insert_with(|| RoleUsageRow {
                role,
                ..Default::default()
            });
            entry.calls += 1;
            entry.tok_in = entry.tok_in.saturating_add(fresh_in);
            entry.tok_out = entry.tok_out.saturating_add(tok_out);
            entry.cache_in = entry.cache_in.saturating_add(cache_in);
            entry.cache_write = entry.cache_write.saturating_add(cache_write);
            match resolved_cost {
                Some(c) => {
                    entry.spend += c;
                    entry.priced_calls += 1;
                }
                None if measured => {
                    entry.unpriced_calls += 1;
                }
                None => {}
            }
        }
        let mut out: Vec<RoleUsageRow> = by_role.into_values().collect();
        out.sort_by(|a, b| {
            Self::role_order(&a.role)
                .cmp(&Self::role_order(&b.role))
                .then_with(|| a.role.cmp(&b.role))
        });
        Ok(out)
    }

    /// Full per-session usage report separating every role and every model used
    /// (including mid-session orchestrator model switches, sub-agents, and all
    /// auxiliary/custom models).
    pub fn session_usage_report(
        &self,
        session_id: i64,
        prices: &crate::settings::Prices,
    ) -> Result<SessionUsageReport> {
        let sess = self.get_session(session_id)?;
        let meta = self.jsonl.read_meta(session_id)?;
        let mode = meta
            .as_ref()
            .map(|m| m.mode.clone())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "ask".into());
        let sub_agent_count =
            std::fs::read_dir(self.jsonl.session_dir(session_id).join("sub_agents"))
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().is_dir())
                        .count() as u64
                })
                .unwrap_or(0);

        let mut stmt = self.conn.prepare_cached(
            "SELECT role, provider, model, tok_in, tok_out, cache_in, cost, cost_known, details              FROM token_usage WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let mut by_role: std::collections::BTreeMap<String, RoleUsageRow> =
            std::collections::BTreeMap::new();
        let mut by_model: std::collections::BTreeMap<(String, String, String), ModelUsageRow> =
            std::collections::BTreeMap::new();
        let mut combined = RoleUsageRow {
            role: "combined".into(),
            ..Default::default()
        };

        let rows = stmt.query_map(params![session_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?
                    .unwrap_or_else(default_usage_role),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, f64>(6)?,
                r.get::<_, i64>(7)? != 0,
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
        for row in rows {
            let (role, provider, model, raw_in, tok_out, cache_in, cost, cost_known, details) =
                row?;
            let role = if role.trim().is_empty() {
                default_usage_role()
            } else {
                role
            };
            let (fresh_in, cache_write, resolved_cost, measured) = Self::resolve_row_accounting(
                &provider,
                &model,
                raw_in,
                tok_out,
                cache_in,
                cost,
                cost_known,
                details.as_deref(),
                prices,
            );
            let r_entry = by_role.entry(role.clone()).or_insert_with(|| RoleUsageRow {
                role: role.clone(),
                ..Default::default()
            });
            r_entry.calls += 1;
            r_entry.tok_in = r_entry.tok_in.saturating_add(fresh_in);
            r_entry.tok_out = r_entry.tok_out.saturating_add(tok_out);
            r_entry.cache_in = r_entry.cache_in.saturating_add(cache_in);
            r_entry.cache_write = r_entry.cache_write.saturating_add(cache_write);

            let m_key = (role.clone(), provider.clone(), model.clone());
            let m_entry = by_model.entry(m_key).or_insert_with(|| ModelUsageRow {
                role: role.clone(),
                provider: provider.clone(),
                model: model.clone(),
                ..Default::default()
            });
            m_entry.calls += 1;
            m_entry.tok_in = m_entry.tok_in.saturating_add(fresh_in);
            m_entry.tok_out = m_entry.tok_out.saturating_add(tok_out);
            m_entry.cache_in = m_entry.cache_in.saturating_add(cache_in);
            m_entry.cache_write = m_entry.cache_write.saturating_add(cache_write);

            combined.calls += 1;
            combined.tok_in = combined.tok_in.saturating_add(fresh_in);
            combined.tok_out = combined.tok_out.saturating_add(tok_out);
            combined.cache_in = combined.cache_in.saturating_add(cache_in);
            combined.cache_write = combined.cache_write.saturating_add(cache_write);

            match resolved_cost {
                Some(c) => {
                    r_entry.spend += c;
                    r_entry.priced_calls += 1;
                    m_entry.spend += c;
                    m_entry.priced_calls += 1;
                    combined.spend += c;
                    combined.priced_calls += 1;
                }
                None if measured => {
                    r_entry.unpriced_calls += 1;
                    m_entry.unpriced_calls += 1;
                    combined.unpriced_calls += 1;
                }
                None => {}
            }
        }

        if let Some(sa) = by_role.get_mut("sub_agent") {
            sa.agent_count = sub_agent_count;
        }
        let mut roles: Vec<RoleUsageRow> = by_role.into_values().collect();
        roles.sort_by(|a, b| {
            Self::role_order(&a.role)
                .cmp(&Self::role_order(&b.role))
                .then_with(|| a.role.cmp(&b.role))
        });

        let mut orchestrator_models = Vec::new();
        let mut sub_agent_models = Vec::new();
        let mut auxiliary_models = Vec::new();
        for m in by_model.into_values() {
            match m.role.as_str() {
                "agent" => orchestrator_models.push(m),
                "sub_agent" => sub_agent_models.push(m),
                _ => auxiliary_models.push(m),
            }
        }
        let sort_models = |list: &mut Vec<ModelUsageRow>| {
            list.sort_by(|a, b| {
                Self::role_order(&a.role)
                    .cmp(&Self::role_order(&b.role))
                    .then_with(|| b.spend.total_cmp(&a.spend))
                    .then_with(|| (b.tok_in + b.tok_out).cmp(&(a.tok_in + a.tok_out)))
                    .then_with(|| a.model.cmp(&b.model))
            });
        };
        sort_models(&mut orchestrator_models);
        sort_models(&mut sub_agent_models);
        sort_models(&mut auxiliary_models);
        let (_, active_models, _) = self.active_usage_marks();
        for list in [
            &mut orchestrator_models,
            &mut sub_agent_models,
            &mut auxiliary_models,
        ] {
            for m in list {
                m.active = active_models.contains(&(m.provider.clone(), m.model.clone()));
            }
        }

        Ok(SessionUsageReport {
            session_id: sess.id,
            project: sess.project,
            title: sess.title.unwrap_or_default(),
            mode,
            roles,
            combined,
            orchestrator_models,
            sub_agent_models,
            auxiliary_models,
        })
    }

    /// Global usage report across all sessions for a given time `period`,
    /// broken down by role, project path, model (with role), and session.
    pub fn global_usage_report(
        &self,
        period: Period,
        prices: &crate::settings::Prices,
    ) -> Result<GlobalUsageReport> {
        if period == Period::AllTime {
            let (max_id, count): (i64, i64) = self.conn.query_row(
                "SELECT COALESCE(MAX(id), 0), COUNT(*) FROM token_usage",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let meta = load_session_meta(&self.conn)?;
            let mut guard = self
                .usage_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cache) = guard.as_mut() {
                let meta_same = cache.session_meta == meta;
                if cache.last_id == max_id && cache.last_count == count && meta_same {
                    let mut report = cache.report(period);
                    self.apply_active_marks(&mut report);
                    return Ok(report);
                }
                if meta_same && max_id > cache.last_id && count >= cache.last_count {
                    let old_count: i64 = self.conn.query_row(
                        "SELECT COUNT(*) FROM token_usage WHERE id <= ?1",
                        params![cache.last_id],
                        |r| r.get(0),
                    )?;
                    if old_count == cache.last_count {
                        let mut stmt = self.conn.prepare_cached(
                            "SELECT session_id, COALESCE(NULLIF(TRIM(role), ''), 'agent'), COALESCE(provider, ''), COALESCE(model, ''), tok_in, tok_out, cache_in, cost, cost_known, details \
                             FROM token_usage WHERE id > ?1 AND id <= ?2 ORDER BY id ASC",
                        )?;
                        let rows = stmt.query_map(params![cache.last_id, max_id], |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, i64>(4)?.max(0) as u64,
                                r.get::<_, i64>(5)?.max(0) as u64,
                                r.get::<_, i64>(6)?.max(0) as u64,
                                r.get::<_, f64>(7)?,
                                r.get::<_, i64>(8)? != 0,
                                r.get::<_, Option<String>>(9)?,
                            ))
                        })?;
                        for row in rows {
                            let (
                                session_id,
                                role,
                                provider,
                                model,
                                raw_in,
                                tok_out,
                                cache_in,
                                cost,
                                cost_known,
                                details,
                            ) = row?;
                            accumulate_usage_row(
                                &mut cache.acc,
                                session_id,
                                role,
                                provider,
                                model,
                                raw_in,
                                tok_out,
                                cache_in,
                                cost,
                                cost_known,
                                details,
                                &meta,
                                prices,
                            );
                        }
                        cache.last_id = max_id;
                        cache.last_count = count;
                        let mut report = cache.report(period);
                        drop(guard);
                        self.apply_active_marks(&mut report);
                        return Ok(report);
                    }
                }
            }
            let mut acc = GlobalUsageAccum::new();
            {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT session_id, COALESCE(NULLIF(TRIM(role), ''), 'agent'), COALESCE(provider, ''), COALESCE(model, ''), tok_in, tok_out, cache_in, cost, cost_known, details \
                     FROM token_usage WHERE id <= ?1 ORDER BY id ASC",
                )?;
                let rows = stmt.query_map(params![max_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?.max(0) as u64,
                        r.get::<_, i64>(5)?.max(0) as u64,
                        r.get::<_, i64>(6)?.max(0) as u64,
                        r.get::<_, f64>(7)?,
                        r.get::<_, i64>(8)? != 0,
                        r.get::<_, Option<String>>(9)?,
                    ))
                })?;
                for row in rows {
                    let (
                        session_id,
                        role,
                        provider,
                        model,
                        raw_in,
                        tok_out,
                        cache_in,
                        cost,
                        cost_known,
                        details,
                    ) = row?;
                    accumulate_usage_row(
                        &mut acc, session_id, role, provider, model, raw_in, tok_out, cache_in,
                        cost, cost_known, details, &meta, prices,
                    );
                }
            }
            let mut report = build_global_report(period, &acc);
            *guard = Some(GlobalUsageCache {
                last_id: max_id,
                last_count: count,
                session_meta: meta,
                acc,
            });
            drop(guard);
            self.apply_active_marks(&mut report);
            return Ok(report);
        }

        let since = period.since_ms(now_ms());
        // If the period window reaches the oldest recorded row, its result is
        // identical to all-time; reuse the cached all-time aggregation instead
        // of rescanning the whole table.
        let min_ts: Option<i64> =
            self.conn
                .query_row("SELECT MIN(timestamp) FROM token_usage", [], |r| r.get(0))?;
        if min_ts.is_some_and(|oldest| since <= oldest) {
            let mut report = self.global_usage_report(Period::AllTime, prices)?;
            report.period = period.as_str().to_string();
            return Ok(report);
        }
        let meta = load_session_meta(&self.conn)?;
        let mut acc = GlobalUsageAccum::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT session_id, COALESCE(NULLIF(TRIM(role), ''), 'agent'), COALESCE(provider, ''), COALESCE(model, ''), tok_in, tok_out, cache_in, cost, cost_known, details \
             FROM token_usage WHERE timestamp >= ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, i64>(6)?.max(0) as u64,
                r.get::<_, f64>(7)?,
                r.get::<_, i64>(8)? != 0,
                r.get::<_, Option<String>>(9)?,
            ))
        })?;
        for row in rows {
            let (
                session_id,
                role,
                provider,
                model,
                raw_in,
                tok_out,
                cache_in,
                cost,
                cost_known,
                details,
            ) = row?;
            accumulate_usage_row(
                &mut acc, session_id, role, provider, model, raw_in, tok_out, cache_in, cost,
                cost_known, details, &meta, prices,
            );
        }
        let mut report = build_global_report(period, &acc);
        self.apply_active_marks(&mut report);
        Ok(report)
    }

    /// Export all `token_usage` rows belonging to `session_id` so branch
    /// snapshots preserve exact Spend, Context, Input/Output/Cache, and
    /// Not Priced accounting per branch.
    pub fn export_usage_rows(&self, session_id: i64) -> Result<Vec<BranchUsageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT turn, timestamp, tok_in, tok_out, cache_in, context_used, cost, \
                    provider, model, role, details, cost_known, estimated_in \
             FROM token_usage WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok(BranchUsageRow {
                turn: r.get(0)?,
                timestamp: r.get(1)?,
                tok_in: r.get(2)?,
                tok_out: r.get(3)?,
                cache_in: r.get(4)?,
                context_used: r.get(5)?,
                cost: r.get(6)?,
                provider: r.get(7)?,
                model: r.get(8)?,
                role: r.get(9)?,
                details: r.get(10)?,
                cost_known: r.get::<_, i64>(11)? != 0,
                estimated_in: r.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Replace all `token_usage` rows for `session_id` with a branch snapshot.
    pub fn replace_usage_rows(&self, session_id: i64, rows: &[BranchUsageRow]) -> Result<()> {
        crate::store::while_busy(|| {
            self.conn.execute(
                "DELETE FROM token_usage WHERE session_id = ?1",
                params![session_id],
            )?;
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO token_usage (session_id,turn,timestamp,tok_in,tok_out,cache_in,context_used,cost,provider,model,role,details,cost_known,estimated_in) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            )?;
            for r in rows {
                stmt.execute(params![
                    session_id,
                    r.turn,
                    r.timestamp,
                    r.tok_in,
                    r.tok_out,
                    r.cache_in,
                    r.context_used,
                    r.cost,
                    r.provider,
                    r.model,
                    r.role,
                    r.details,
                    r.cost_known,
                    r.estimated_in,
                ])?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_query_session_usage() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/test").unwrap();
        db.record_usage_role(
            s.id,
            1,
            1000,
            150,
            200,
            Some(0.002),
            "p1",
            "m1",
            "agent",
            &crate::provider::UsageDetails {
                input_known: true,
                ..Default::default()
            },
        )
        .unwrap();
        db.record_usage_role(
            s.id,
            2,
            1200,
            250,
            400,
            Some(0.003),
            "p1",
            "m1",
            "agent",
            &crate::provider::UsageDetails {
                input_known: true,
                ..Default::default()
            },
        )
        .unwrap();

        let u = db.session_usage(s.id, &Default::default()).unwrap();
        assert_eq!(u.tok_in, 1600, "legacy rows report fresh TokIn");
        assert_eq!(u.cache_in, 600);
        assert_eq!(u.used, 1200);
        assert_eq!(u.tok_out, 400);
        assert!((u.spend - 0.005).abs() < 1e-6);

        let hour_agg = db.aggregate_usage(Period::Hour).unwrap();
        assert_eq!(hour_agg.tok_in, 1600);
        assert_eq!(hour_agg.tok_out, 400);
        assert_eq!(hour_agg.cache_in, 600);
        assert!((hour_agg.spend - 0.005).abs() < 1e-6);

        let all_agg = db.aggregate_usage(Period::AllTime).unwrap();
        assert_eq!(all_agg.tok_in, 1600);
    }

    #[test]
    fn fresh_tok_in_is_separate_from_cache_read_and_cache_write() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/test").unwrap();
        db.record_usage_role(
            s.id,
            1,
            300,
            50,
            900,
            Some(0.002),
            "p1",
            "m1",
            "agent",
            &crate::provider::UsageDetails {
                measured: true,
                input_known: true,
                output_known: true,
                input_excludes_cache: true,
                cache_write: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        let u = db.session_usage(s.id, &Default::default()).unwrap();
        assert_eq!(u.tok_in, 300, "TokIn stores fresh input only");
        assert_eq!(u.cache_in, 900);
        assert_eq!(u.cache_write, 200);
        assert_eq!(u.used, 1400, "context keeps fresh + cache read + write");
        let turns = db.turn_usage_before(s.id, None).unwrap();
        assert_eq!(turns[0].tok_in, 300);
        assert_eq!(turns[0].cache_in, 900);
        assert_eq!(turns[0].cache_write, 200);
    }

    #[test]
    fn an_unknown_input_count_stays_unknown_in_context_usage() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/test").unwrap();
        db.record_usage_role(
            s.id,
            1,
            0,
            10,
            0,
            None,
            "p1",
            "m1",
            "agent",
            &crate::provider::UsageDetails {
                input_known: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(db.session_usage(s.id, &Default::default()).unwrap().used, 0);
        let estimated: i64 = db
            .conn()
            .query_row(
                "SELECT estimated_in FROM token_usage WHERE session_id=?1",
                [s.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            estimated, 0,
            "the retired historical column never receives a fabricated count"
        );
    }

    #[test]
    fn unpriced_models_lists_distinct_provider_model_pairs_in_order() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/test").unwrap();
        let details = crate::provider::UsageDetails {
            input_known: true,
            output_known: true,
            ..Default::default()
        };
        for (prov, model) in [
            ("9router", "ag/gemini-unpriced"),
            ("9router", "ag/gemini-unpriced"),
            ("TokenHarbor", "deepseek-v4.1-flash"),
        ] {
            db.record_usage_role(s.id, 1, 100, 20, 0, None, prov, model, "agent", &details)
                .unwrap();
        }
        let u = db.session_usage(s.id, &Default::default()).unwrap();
        assert_eq!(u.unpriced_calls, 3);
        assert_eq!(
            u.unpriced_models,
            vec![
                "9router:ag/gemini-unpriced".to_string(),
                "TokenHarbor:deepseek-v4.1-flash".to_string()
            ]
        );
        assert_eq!(
            u.unpriced_model_counts,
            vec![
                UnpricedModel {
                    model: "9router:ag/gemini-unpriced".to_string(),
                    requests: 2,
                },
                UnpricedModel {
                    model: "TokenHarbor:deepseek-v4.1-flash".to_string(),
                    requests: 1,
                },
            ]
        );
    }

    #[test]
    fn usage_reports_separate_all_roles_models_and_projects() {
        let db = Db::memory().unwrap();
        let s1 = db.create_session("/work/alpha").unwrap();
        let s2 = db.create_session("/work/beta").unwrap();
        let d_excl = crate::provider::UsageDetails {
            input_known: true,
            output_known: true,
            input_excludes_cache: true,
            cache_write: Some(400),
            ..Default::default()
        };
        // Session 1: 2 orchestrator models (mid-session switch), 1 sub_agent, compact, sanitizer, classifier, title
        db.record_usage_role(
            s1.id,
            1,
            1000,
            200,
            5000,
            Some(0.05),
            "Anthropic",
            "claude-sonnet",
            "agent",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            2,
            500,
            100,
            2000,
            Some(0.0),
            "TokenHarbor",
            "mimo:free",
            "agent",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            2,
            800,
            150,
            1000,
            Some(0.01),
            "OpenAI",
            "gpt-5.4-mini",
            "sub_agent",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            2,
            300,
            40,
            0,
            Some(0.001),
            "OpenAI",
            "gpt-5.4-mini",
            "compact",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            2,
            120,
            20,
            0,
            Some(0.0),
            "TokenHarbor",
            "mimo:free",
            "sanitizer",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            2,
            90,
            10,
            0,
            Some(0.0005),
            "Anthropic",
            "claude-haiku",
            "classifier",
            &d_excl,
        )
        .unwrap();
        db.record_usage_role(
            s1.id,
            1,
            60,
            8,
            0,
            Some(0.0),
            "TokenHarbor",
            "mimo:free",
            "title",
            &d_excl,
        )
        .unwrap();
        // Session 2 on /work/beta
        db.record_usage_role(
            s2.id,
            1,
            2000,
            300,
            1000,
            Some(0.08),
            "Anthropic",
            "claude-sonnet",
            "agent",
            &d_excl,
        )
        .unwrap();

        let prices = Default::default();
        let rep = db.session_usage_report(s1.id, &prices).unwrap();
        assert_eq!(rep.roles.len(), 6);
        assert_eq!(rep.roles[0].role, "agent");
        assert_eq!(
            rep.roles[0].tok_in, 1500,
            "orchestrator must not include sub_agent or auxiliary"
        );
        assert_eq!(rep.roles[1].role, "sub_agent");
        assert_eq!(rep.roles[1].tok_in, 800);
        assert_eq!(rep.orchestrator_models.len(), 2);
        assert_eq!(rep.sub_agent_models.len(), 1);
        assert_eq!(rep.auxiliary_models.len(), 4);
        assert_eq!(rep.combined.tok_in, 1500 + 800 + 300 + 120 + 90 + 60);
        assert_eq!(rep.combined.cache_in, 8000);

        let glob = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(glob.sessions_count, 2);
        assert_eq!(glob.projects_count, 2);
        assert_eq!(glob.projects.len(), 2);
        assert_eq!(glob.combined.tok_in, rep.combined.tok_in + 2000);

        assert_eq!(Period::parse("today"), Some(Period::Day));
        assert_eq!(Period::parse("7d"), Some(Period::Week));
        assert_eq!(Period::parse("30d"), Some(Period::Month));
        assert_eq!(Period::parse("all"), Some(Period::AllTime));
        assert_eq!(Period::parse("bogus"), None);
    }

    #[test]
    fn global_usage_cache_tracks_appends_and_rewrites() {
        let db = Db::memory().unwrap();
        let s = db.create_session("/work/cache").unwrap();
        let details = crate::provider::UsageDetails {
            input_known: true,
            output_known: true,
            input_excludes_cache: true,
            cache_write: Some(400),
            ..Default::default()
        };
        db.record_usage_role(
            s.id,
            1,
            1000,
            100,
            500,
            Some(0.05),
            "p",
            "m",
            "agent",
            &details,
        )
        .unwrap();
        let prices = Default::default();
        let first = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(first.combined.calls, 1);
        assert_eq!(first.combined.tok_in, 1000);
        assert_eq!(first.combined.cache_write, 400);

        // Append-only change: the cached accumulator picks up the new row.
        db.record_usage_role(
            s.id,
            2,
            800,
            50,
            0,
            Some(0.0),
            "p",
            "m2",
            "sub_agent",
            &crate::provider::UsageDetails {
                input_known: true,
                output_known: true,
                input_excludes_cache: true,
                ..Default::default()
            },
        )
        .unwrap();
        let second = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(second.combined.calls, 2);
        assert_eq!(second.combined.tok_in, 1800);
        assert_eq!(second.sessions.len(), 1);
        assert_eq!(second.sessions[0].calls, 2);

        // Rewind/branch rewrite replaces rows with new ids: the cache detects
        // the missing old rows and rebuilds instead of double-counting.
        let rows = db.export_usage_rows(s.id).unwrap();
        db.replace_usage_rows(s.id, &rows[..1]).unwrap();
        let third = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(third.combined.calls, 1);
        assert_eq!(third.combined.tok_in, 1000);
        assert_eq!(third.combined.cache_write, 400);

        // A window that reaches the oldest row reuses the all-time totals.
        let year = db.global_usage_report(Period::Year, &prices).unwrap();
        assert_eq!(year.period, "year");
        assert_eq!(year.combined.calls, third.combined.calls);
        assert_eq!(year.sessions.len(), third.sessions.len());

        // Repeated cache reads replace/reuse the single accumulator; they must
        // never append duplicate sessions/models or grow without bound.
        for _ in 0..50 {
            let again = db.global_usage_report(Period::AllTime, &prices).unwrap();
            assert_eq!(again.combined.calls, 1);
            assert_eq!(again.sessions.len(), 1);
            assert_eq!(again.models.len(), 1);
            assert_eq!(again.projects.len(), 1);
            assert_eq!(again.roles.len(), 1);
        }

        // Holding a session's lease marks that session, its project, and the
        // model configured by it as active; releasing clears the marks.
        let root = db.jsonl.root().to_path_buf();
        std::fs::create_dir_all(root.join("run")).unwrap();
        let lease = crate::lock::exclusive(
            &crate::store::run_files::lease(&root, s.id),
            crate::lock::Wait::No,
        )
        .unwrap();
        let live = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(live.active_count, 1);
        assert_eq!(live.active_sessions.len(), 1);
        assert_eq!(live.active_sessions[0].session_id, s.id);
        assert_eq!(live.active_sessions[0].provider, "p");
        assert_eq!(live.active_sessions[0].model, "m");
        assert!(live
            .sessions
            .iter()
            .any(|row| row.session_id == s.id && row.active));
        assert!(live.projects.iter().all(|row| row.active));
        assert!(live
            .models
            .iter()
            .any(|row| row.active && row.provider == "p" && row.model == "m"));
        drop(lease);
        let idle = db.global_usage_report(Period::AllTime, &prices).unwrap();
        assert_eq!(idle.active_count, 0);
        assert!(idle.active_sessions.is_empty());
        assert!(idle.sessions.iter().all(|row| !row.active));
        assert!(idle.projects.iter().all(|row| !row.active));
        assert!(idle.models.iter().all(|row| !row.active));
    }
}
