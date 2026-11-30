//! 路由核心：RouterState（会话粘性 / 限额冻结 / 用量均衡）+ 选路排序 + 计费。
//!
//! 拆分说明（行为保持，v2.1 结构整理）：
//! - `state/`：RouterState 定义与核心逻辑（含字段私有访问的多个 impl 块）
//!   - `state/mod.rs`   生命周期、冻结、绑定、选 key、快照
//!   - `state/config.rs` 权重/供应商/价格/等价组/自定义别名配置读写
//!   - `state/v2.rs`     v2 分层配置（providers/logical/virtual）编辑与视图
//!   - `state/routing.rs` route_aliases：请求模型名展开为物理候选
//!   - `state/keys.rs`   key 引用、已知名集合、v2 物理引用推导、rebind 清理
//! - `selection.rs` 排序/加权采样/自定义 key 名归一（纯函数）
//! - `freeze.rs`    配额/鉴权失败/retry-after 解析与冻结判定（纯函数）
//! - `costing.rs`    用量快照计费（纯函数）
//! - `util.rs`       权重名校验、排序 join（纯函数）
//! - `tests.rs`      RouterState/选路/解析共同测试

pub(crate) mod costing;
pub(crate) mod failure;
pub(crate) mod freeze;
pub(crate) mod selection;
pub(crate) mod state;
#[cfg(test)]
mod tests;
pub(crate) mod util;

pub(crate) use failure::{
    apply_embedded_failure, circuit_breaker_on_exhaustion, extract_stream_error_event,
    handle_connect_failure, handle_embedded_failure, handle_response_failure, note_stream_break,
    note_success_differential, note_zero_output_incomplete, scan_error_event_text, FailureAction,
};
pub(crate) use state::config::PhysicalModelPatch;
pub use state::{NoAvailableKeyError, RouterState};

/// key × 模型级“不支持”状态：同一供应商不同 key 的订阅/套餐支持的模型不同，
/// 上游明确拒绝（如 ark coding plan 404）时记录，按阶梯退避定期 probe，
/// 达到 1 天及以上即永久失效，仅可通过 dashboard 刷新按钮重置。
#[derive(Clone, Debug)]
pub struct UnsupportedEntry {
    pub last_error: String,
    pub attempt: u32,
    pub last_error_at: f64,
    pub retry_at: f64,
    pub permanent: bool,
}
