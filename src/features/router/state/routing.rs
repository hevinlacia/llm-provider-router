//! RouterState route_aliases：请求模型名展开为物理候选列表。
//!
//! 视觉感知选路（2026-12-21）：请求携带图片内容时，只在 `supports_image` 的物理
//! 候选里选——否则会随机落到文本候选，上游静默丢图（模型"看不到图"，
//! 2026-12-21 DSK 实测）。全候选均无 vision 能力时返回空集，由调用方显式 4xx
//!（比静默发错更诚实，与 `input_file` 的处理口径一致）。

use super::RouterState;
use crate::config::ModelAlias;
use crate::config_v2::{self, TargetCandidate, V2Strategy};
use crate::features::router::selection::{
    drop_exhausted_candidates, order_targets, usage_preferred_index,
};

/// 视觉感知选路结果。
pub struct RoutedCandidates {
    pub items: Vec<ModelAlias>,
    /// true = 请求带图、该逻辑路由原本有候选、但没有任何 vision 候选。
    /// 调用方应显式 4xx（no_vision_model），不要静默把图发给文本模型。
    pub vision_filtered_empty: bool,
}

impl RouterState {
    /// 物理模型是否声明支持图片输入（v2 `models` 表 `supports_image`；
    /// 未声明 = 不支持——宁可显式拒绝也不静默丢图）。
    fn physical_supports_image(&self, alias: &ModelAlias) -> bool {
        let key = format!("{}/{}", alias.provider(), alias.upstream_model());
        self.v2
            .models
            .get(&key)
            .and_then(|pm| pm.supports_image)
            .unwrap_or(false)
    }

    pub fn route_aliases(&mut self, model_name: &str, session_id: Option<&str>) -> Vec<ModelAlias> {
        self.route_aliases_inner(model_name, session_id, false)
            .items
    }

    /// 带图请求的视觉感知选路。`has_image` 由调用方对（delta 重组后的）完整
    /// payload 递归探测得出。返回 `vision_filtered_empty = true` 时调用方应
    /// 显式 4xx。
    pub fn route_aliases_vision_aware(
        &mut self,
        model_name: &str,
        session_id: Option<&str>,
        has_image: bool,
    ) -> RoutedCandidates {
        self.route_aliases_inner(model_name, session_id, has_image)
    }

    fn route_aliases_inner(
        &mut self,
        model_name: &str,
        session_id: Option<&str>,
        has_image: bool,
    ) -> RoutedCandidates {
        // 请求名即逻辑模型名（或 custom alias），resolve_targets 会嵌套展开到物理候选。
        let expanded: Vec<(String, Vec<TargetCandidate>)> = {
            let cfg = &self.v2;
            config_v2::resolve_targets(cfg, model_name)
                .map(|c| vec![(model_name.to_string(), c)])
                .unwrap_or_default()
        };
        let mut pre_filter_len = 0usize;
        // custom model aliases（运行时 API 手动新增的扁平逻辑模型）
        let customs = self.custom_alias_models();
        let mut out = Vec::new();
        for (name, candidates) in expanded {
            pre_filter_len += candidates.len();
            // 带图请求只在 vision 候选里选（supports_image）；全员非 vision 时
            // 保留空集，调用方显式 4xx——比静默发给文本候选丢图更诚实。
            let candidates = if has_image {
                candidates
                    .into_iter()
                    .filter(|c| self.physical_supports_image(&c.model))
                    .collect::<Vec<_>>()
            } else {
                candidates
            };
            // priority 策略：耗尽候选软降级（全部耗尽时保留原列表，freeze 兜底）。
            let candidates = if matches!(
                candidates.first().map(|c| &c.strategy),
                Some(&V2Strategy::Priority)
            ) {
                let names: Vec<String> = candidates
                    .iter()
                    .flat_map(|c| c.model.keys.iter().map(|k| k.name.clone()))
                    .collect();
                match self.usage_store.key_token_totals_today(&names) {
                    Ok(totals) => drop_exhausted_candidates(candidates, &totals),
                    Err(_) => candidates,
                }
            } else {
                candidates
            };
            let preferred = if matches!(
                candidates.first().map(|c| &c.strategy),
                Some(&V2Strategy::UsageAware)
            ) {
                usage_preferred_index(&self.usage_store, &name, &candidates)
            } else {
                None
            };
            out.extend(order_targets(candidates, session_id, preferred));
        }
        if let Some(model) = customs.get(model_name) {
            let keep = !has_image || self.physical_supports_image(model);
            if keep {
                out.push(model.clone());
            }
        }
        // 测试钩子：handler 级集成测试直接注册的路由别名（生产构建不编译）。
        // 带图过滤下测试钩子别名按原样保留（查不到 v2 物理表；要验过滤用 v2 配置）。
        #[cfg(test)]
        if let Some(alias) = self.test_aliases.get(model_name) {
            out.push(alias.clone());
        }
        let vision_filtered_empty = has_image && pre_filter_len > 0 && out.is_empty();
        RoutedCandidates {
            items: out,
            vision_filtered_empty,
        }
    }

    /// 测试钩子：注册路由别名供 handler 级集成测试使用（生产构建不编译）。
    #[cfg(test)]
    pub(crate) fn install_test_alias(&mut self, alias: ModelAlias) {
        self.test_aliases.insert(alias.alias.clone(), alias);
    }
}
