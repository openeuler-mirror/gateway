use async_trait::async_trait;
use serde_json::Value;

/// Read-only live-config view for the dashboard. Same trait-over-concrete-type
/// pattern as `TraceApi`: boom-dashboard consumes `Arc<dyn ConfigViewApi>`
/// without depending on boom-config/boom-provider; boom-main implements it over
/// `AppState` (inner `ArcSwap` + DB overlay + secret masking).
///
/// These reads deliberately bypass the `AdminCommand` channel. The channel is
/// a serialized control lane — a slow command (DB lock wait, wedged statement)
/// used to queue every config-page load and status poll behind it, turning a
/// single stuck write into a dashboard-wide "loading forever" (CLAUDE.md §5
/// for the write path; reads have no ordering requirement against writes
/// because writes only reply after their DB commit + memory apply).
#[async_trait]
pub trait ConfigViewApi: Send + Sync + 'static {
    /// Live process config as JSON, with the DB-owned runtime sections
    /// overlaid and secrets masked. Backs `GET /admin/config`.
    async fn config_json(&self) -> Result<Value, String>;

    /// Declarative field manifest (CLAUDE.md §9 single source of truth).
    /// Pure computation over `boom_config::manifest` — no state, no await.
    /// Backs `GET /admin/config/schema`.
    fn config_schema_json(&self) -> Value;
}
