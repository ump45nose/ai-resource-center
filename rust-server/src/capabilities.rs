use crate::auth::{authorize, AuthContext};
use crate::channel_rules::{
    archive_labels_json, non_empty_str, str_field, tag_labels_json, task_block, usage_labels_json,
};
use crate::domain::normalize_headers;
use crate::errors::{public_value, Problem};
use crate::evaluations::{
    eval_offering, eval_task, maint_summary, maint_task_for,
};
use crate::fetcher::Fetcher;
use crate::gateway::{gw_accept_external, op_start};
use crate::policy_health::{auto_scope, policies};
use crate::resources::{
    apply_changes, bookmark_plan, channel_lifecycle, create_channel, credential_choices,
    ensure_site, historical_evaluations, list_attention, list_checkins, list_models, list_sites,
    normalize_binding, overview, paginate, pool_candidates, preview_changes, public_channel,
    query_history, save_credential, select_credential, site_detail, update_resource, validate_pool,
    CheckinQuery, HistoryQuery, ModelQuery, SiteQuery,
};
use crate::rp_sync;
use crate::scans::scan_candidates;
use crate::sources::{get_source, list_sources, save_source, update_source};
use crate::store::Store;
use crate::upstream::{
    distribution_confirm, distribution_credential, distribution_diff, distribution_jobs,
    distribution_list, distribution_preview, distribution_reconcile, distribution_resolve,
    distribution_retry, distribution_save,
};
use crate::validation::{
    account_fields_schema, archive_reason_enum, binding_schema, channel_fields_schema,
    listing_fields, policy_fields_schema, pool_schema, purpose_enum, rp_edit_fields, s_any_str,
    s_arr, s_iso_dt, s_strict_obj, s_text, s_version, site_fields_schema, source_fields_schema,
    target_id_enum, task_ref_schema, usage_enum, FieldSpec, VSchema,
};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

pub struct CapabilityMeta {
    pub id: &'static str,
    pub name: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub description: &'static str,
    pub schema: VSchema,
    pub write: bool,
    pub accepted: bool,
    pub mcp: bool,
    pub roles: &'static [&'static str],
}

pub fn all_capabilities() -> &'static [CapabilityMeta] {
    static CAPS: OnceLock<Vec<CapabilityMeta>> = OnceLock::new();
    CAPS.get_or_init(build_capabilities)
}

pub fn find_capability_by_route(method: &str, sub_path: &str) -> Option<&'static CapabilityMeta> {
    all_capabilities()
        .iter()
        .find(|c| c.method == method && route_matches(c.path, sub_path).is_some())
}

pub fn route_matches(pattern: &str, actual: &str) -> Option<Vec<(String, String)>> {
    let p_segs: Vec<&str> = pattern.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let a_segs: Vec<&str> = actual.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if p_segs.len() != a_segs.len() {
        return None;
    }
    let mut params = Vec::new();
    for (p, a) in p_segs.into_iter().zip(a_segs) {
        if let Some(param_name) = p.strip_prefix(':') {
            if a.is_empty() {
                return None;
            }
            params.push((param_name.to_string(), a.to_string()));
        } else if p != a {
            return None;
        }
    }
    Some(params)
}

fn build_capabilities() -> Vec<CapabilityMeta> {
    let mut v = Vec::with_capacity(64);
    let mut add = |id: &'static str,
                   name: &'static str,
                   method: &'static str,
                   path: &'static str,
                   description: &'static str,
                   fields: Vec<FieldSpec>,
                   write: bool,
                   accepted: bool,
                   mcp: bool,
                   roles: &'static [&'static str]| {
        v.push(CapabilityMeta {
            id,
            name,
            method,
            path,
            description,
            schema: s_strict_obj(fields),
            write,
            accepted,
            mcp,
            roles,
        });
    };

    add(
        "list_rp_connections",
        "resource_list_rp_connections",
        "GET",
        "/rp/connections",
        "酒馆连接与同步状态",
        vec![FieldSpec::opt("channelId", s_text())],
        false,
        false,
        true,
        &["rp", "connector"],
    );
    add(
        "capabilities",
        "resource_capabilities",
        "GET",
        "/capabilities",
        "已实现及当前启用的能力，供前端按实际状态接入",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "overview",
        "resource_overview",
        "GET",
        "/overview",
        "今日资源、权益、签到和待处理事项",
        vec![],
        false,
        false,
        true,
        &[],
    );
    {
        let mut lf = vec![
            FieldSpec::opt("cursor", s_any_str()),
            FieldSpec::opt(
                "limit",
                VSchema::Int {
                    min: Some(1),
                    max: Some(200),
                    coerce: true,
                },
            ),
            FieldSpec::opt("siteId", s_text()),
            FieldSpec::opt("start_date", s_any_str()),
            FieldSpec::opt("end_date", s_any_str()),
        ];
        add(
            "list_checkins",
            "resource_list_checkins",
            "GET",
            "/checkins",
            "按业务日期和受益账号归并签到记录，保留最新尝试和已确认成果",
            std::mem::take(&mut lf),
            false,
            false,
            true,
            &[],
        );
    }
    {
        let mut f = listing_fields();
        f.extend([
            FieldSpec::opt("purpose", purpose_enum()),
            FieldSpec::opt("usage", usage_enum()),
            FieldSpec::opt("archiveReason", archive_reason_enum()),
            FieldSpec::opt("status", s_text()),
            FieldSpec::opt("tag", s_text()),
            FieldSpec::opt("capability", s_text()),
            FieldSpec::opt("application", s_text()),
            FieldSpec::opt("recoveryState", s_text()),
        ]);
        add(
            "list_sites",
            "resource_list_sites",
            "GET",
            "/sites",
            "按站点聚合查询来源和渠道",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    add(
        "bookmark_plan",
        "resource_bookmark_plan",
        "GET",
        "/bookmarks",
        "按通用、生图、视频、酒馆及归档原因生成 Chrome 书签分类",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "get_site",
        "resource_get_site",
        "GET",
        "/sites/:id",
        "查看站点账号、渠道、签到与权益",
        vec![FieldSpec::req("id", s_text())],
        false,
        false,
        true,
        &[],
    );
    {
        let mut f = listing_fields();
        f.extend([
            FieldSpec::opt("purpose", purpose_enum()),
            FieldSpec::opt("tag", s_text()),
            FieldSpec::opt("capability", s_text()),
            FieldSpec::opt("application", s_text()),
            FieldSpec::opt("availability", s_text()),
            FieldSpec::opt(
                "capabilityClass",
                VSchema::Enum(vec!["strong", "execution", "unclassified"]),
            ),
        ]);
        add(
            "list_models",
            "resource_list_models",
            "GET",
            "/models",
            "按具体模型查询可用渠道与验证结果",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    add(
        "list_attention",
        "resource_list_attention",
        "GET",
        "/attention",
        "需要人工处理的事项，不包含普通维护错误",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "update_attention",
        "resource_update_attention",
        "PATCH",
        "/attention/:id",
        "标记已读或稍后处理，不改变资源状态",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("state", VSchema::Enum(vec!["open", "read", "snoozed"])),
        ],
        true,
        false,
        true,
        &[],
    );
    {
        let mut f = listing_fields();
        f.extend([
            FieldSpec::opt("siteId", s_text()),
            FieldSpec::opt("channelId", s_text()),
            FieldSpec::opt("modelId", s_text()),
            FieldSpec::opt("from", s_iso_dt()),
            FieldSpec::opt("to", s_iso_dt()),
            FieldSpec::opt(
                "kind",
                VSchema::Enum(vec!["calls", "changes", "operations"]),
            ),
        ]);
        add(
            "history",
            "resource_history",
            "GET",
            "/history",
            "查看维护、调用和修改历史，保留来源与覆盖范围",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    add(
        "create_site",
        "resource_create_site",
        "POST",
        "/sites",
        "新增站点资料，不调用上游",
        vec![FieldSpec::req("data", site_fields_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "create_account",
        "resource_create_account",
        "POST",
        "/accounts",
        "新增独立账号和权益规则",
        vec![FieldSpec::req("data", account_fields_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "create_channel",
        "resource_create_channel",
        "POST",
        "/channels",
        "新增调用连接，默认通用且暂停",
        vec![FieldSpec::req("data", channel_fields_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_site",
        "resource_update_site",
        "PATCH",
        "/sites/:id",
        "更新人工资料并校验版本",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", site_fields_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_account",
        "resource_update_account",
        "PATCH",
        "/accounts/:id",
        "更新人工资料并校验版本",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", account_fields_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_channel",
        "resource_update_channel",
        "PATCH",
        "/channels/:id",
        "更新人工资料并校验版本",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", channel_fields_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_credential",
        "resource_update_credential",
        "PUT",
        "/channels/:id/credential",
        "保存推理 key，不回显、不触发上游请求",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("key", s_text()),
        ],
        true,
        false,
        false,
        &[],
    );
    add(
        "credential_choices",
        "resource_credential_choices",
        "GET",
        "/channels/:id/credentials",
        "列出同账号已保存的调用凭据，不回显 key",
        vec![FieldSpec::req("id", s_text())],
        false,
        false,
        true,
        &[],
    );
    add(
        "select_credential",
        "resource_select_credential",
        "POST",
        "/channels/:id/credentials/select",
        "关联同账号凭据，保留归档和暂停",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("choiceId", s_text()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "channel_lifecycle",
        "resource_channel_lifecycle",
        "POST",
        "/channels/:id/lifecycle",
        "归档、暂停、复查或永久移除",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req(
                "action",
                VSchema::Enum(vec!["archive", "pause", "resume", "review", "remove"]),
            ),
            FieldSpec::opt("reason", archive_reason_enum()),
            FieldSpec::opt("note", s_any_str()),
            FieldSpec::opt("recoveryEnabled", VSchema::Bool),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "sync_targets",
        "resource_sync_targets",
        "GET",
        "/sync/targets",
        "独立同步目标与回执状态",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "sync_target_update",
        "resource_sync_target_update",
        "PATCH",
        "/sync/targets/:id",
        "配置同步目标，首次接管必须预览确认",
        vec![
            FieldSpec::req("id", target_id_enum()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req(
                "changes",
                s_strict_obj(vec![
                    FieldSpec::opt("enabled", VSchema::Bool),
                    FieldSpec::opt("sourceId", s_text()),
                    FieldSpec::opt("databaseId", s_text()),
                    FieldSpec::opt("dataSourceId", s_text()),
                    FieldSpec::opt("rootId", s_text()),
                ]),
            ),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "sync_target_credential",
        "resource_sync_target_credential",
        "PUT",
        "/sync/targets/:id/credential",
        "保存镜像服务凭据",
        vec![
            FieldSpec::req("id", VSchema::Enum(vec!["notion"])),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("key", s_text()),
        ],
        true,
        false,
        false,
        &[],
    );
    add(
        "sync_preview",
        "resource_sync_preview",
        "POST",
        "/sync/targets/:id/preview",
        "预览新增、修改、停用和托管字段冲突",
        vec![FieldSpec::req("id", target_id_enum())],
        true,
        false,
        true,
        &[],
    );
    add(
        "sync_confirm",
        "resource_sync_confirm",
        "POST",
        "/sync/targets/:id/confirm",
        "确认首次接管，后续保存自动排队",
        vec![
            FieldSpec::req("id", target_id_enum()),
            FieldSpec::req("previewId", s_text()),
            FieldSpec::opt("subjectIds", s_arr(s_text(), Some(1), None)),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "sync_jobs",
        "resource_sync_jobs",
        "GET",
        "/sync/jobs",
        "查看同步任务与失败原因",
        vec![
            FieldSpec::opt("target", target_id_enum()),
            FieldSpec::opt("subject", s_text()),
        ],
        false,
        false,
        true,
        &[],
    );
    add(
        "sync_diff",
        "resource_sync_diff",
        "GET",
        "/sync/jobs/:id/diff",
        "查看托管字段的两侧差异，不返回凭据",
        vec![FieldSpec::req("id", s_text())],
        false,
        false,
        true,
        &[],
    );
    add(
        "sync_retry",
        "resource_sync_retry",
        "POST",
        "/sync/jobs/:id/retry",
        "重试幂等同步任务",
        vec![FieldSpec::req("id", s_text())],
        true,
        false,
        true,
        &[],
    );
    add(
        "sync_resolve",
        "resource_sync_resolve",
        "POST",
        "/sync/jobs/:id/resolve",
        "采用目标配置或恢复中心配置",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("choice", VSchema::Enum(vec!["target", "center"])),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "preview_changes",
        "resource_preview_changes",
        "POST",
        "/changes/preview",
        "预览站点合并或渠道批量整理，保留独立账号余额",
        vec![
            FieldSpec::req(
                "action",
                VSchema::Enum(vec!["merge_sites", "purpose", "pause", "remove"]),
            ),
            FieldSpec::req("ids", s_arr(s_text(), Some(1), None)),
            FieldSpec::opt("targetId", s_text()),
            FieldSpec::opt("purpose", purpose_enum()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "apply_changes",
        "resource_apply_changes",
        "POST",
        "/changes/:id/apply",
        "应用已确认范围，版本变化时停止",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("requestId", s_text()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "get_policies",
        "resource_get_policies",
        "GET",
        "/policies",
        "自动维护周期、验证预算和评价阈值",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "update_policies",
        "resource_update_policies",
        "PATCH",
        "/policies",
        "配置自动维护，不立即运行任务",
        vec![FieldSpec::req(
            "changes",
            policy_fields_schema().patch_object(),
        )],
        true,
        false,
        true,
        &[],
    );
    add(
        "list_sources",
        "resource_list_sources",
        "GET",
        "/sources",
        "来源接入、同步状态和本次数据变化",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "check_source",
        "resource_check_source",
        "POST",
        "/sources/:id/check",
        "检查来源授权与可同步能力，不运行任务",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("requestId", s_text()),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "preview_source",
        "resource_preview_source",
        "POST",
        "/sources/:id/preview",
        "预览首次同步的站点和渠道范围，不导入",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("requestId", s_text()),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "create_source",
        "resource_create_source",
        "POST",
        "/sources",
        "配置同步来源，凭据通过单独受限接口保存",
        vec![FieldSpec::req("data", source_fields_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_source",
        "resource_update_source",
        "PATCH",
        "/sources/:id",
        "修改来源地址、启停及配置",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", source_fields_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "source_credential",
        "resource_source_credential",
        "PUT",
        "/sources/:id/credential",
        "保存来源管理凭据",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("key", s_text()),
        ],
        true,
        false,
        false,
        &[],
    );
    add(
        "get_operation",
        "resource_get_operation",
        "GET",
        "/operations/:id",
        "查询同步、扫描或测试的逐项进度及结果",
        vec![FieldSpec::req("id", s_text())],
        false,
        false,
        true,
        &[],
    );
    {
        let mut f = listing_fields();
        f.extend([
            FieldSpec::opt("channelId", s_text()),
            FieldSpec::opt("modelId", s_text()),
        ]);
        add(
            "list_evaluations",
            "resource_list_evaluations",
            "GET",
            "/evaluations",
            "历史实测与本轮任务验证，历史结果不冒充当前成功率",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    {
        let mut f = listing_fields();
        f.extend([
            FieldSpec::opt("state", s_text()),
            FieldSpec::opt("kind", s_text()),
        ]);
        add(
            "list_operations",
            "resource_list_operations",
            "GET",
            "/operations",
            "扫描与测试运行列表",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    add(
        "sync_source",
        "resource_sync_source",
        "POST",
        "/sources/:id/sync",
        "同步来源配置和新增调用记录，不触发模型请求",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("requestId", s_text()),
            FieldSpec::def(
                "scope",
                VSchema::Enum(vec!["all", "inventory", "calls"]),
                json!("all"),
            ),
            FieldSpec::opt("previewId", s_text()),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "maintenance_status",
        "resource_maintenance_status",
        "GET",
        "/maintenance",
        "扫描、验证预算和逐渠道等待原因",
        vec![],
        false,
        false,
        true,
        &[],
    );
    add(
        "maintain_channels",
        "resource_maintain_channels",
        "POST",
        "/maintenance/runs",
        "扫描渠道并按策略安排任务验证与恢复",
        vec![
            FieldSpec::req("requestId", s_text()),
            FieldSpec::opt("channelIds", s_arr(s_text(), Some(1), None)),
            FieldSpec::opt("siteIds", s_arr(s_text(), Some(1), None)),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "scan_models",
        "resource_scan_models",
        "POST",
        "/scans",
        "批量扫描目录、站方模型表现和 key 可见模型，遵守禁止测活标签",
        vec![
            FieldSpec::req("requestId", s_text()),
            FieldSpec::opt("channelIds", s_arr(s_text(), Some(1), None)),
            FieldSpec::opt("siteIds", s_arr(s_text(), Some(1), None)),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "scan_candidates",
        "resource_scan_candidates",
        "GET",
        "/channels/:id/candidates",
        "查看扫描后的任务验证候选",
        vec![FieldSpec::req("id", s_text())],
        false,
        false,
        true,
        &[],
    );
    add(
        "evaluate",
        "resource_evaluate",
        "POST",
        "/evaluations",
        "安排已有 cron 或明确启用的小任务验证",
        vec![
            FieldSpec::req("requestId", s_text()),
            FieldSpec::req("channelId", s_text()),
            FieldSpec::req("modelId", s_text()),
            FieldSpec::opt("taskRef", task_ref_schema()),
            FieldSpec::opt("bindingId", s_text()),
            FieldSpec::opt(
                "executionMode",
                VSchema::Enum(vec!["preview", "scheduled"]),
            ),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "apply_channel",
        "resource_apply_channel",
        "POST",
        "/channels/:id/apply",
        "将已验证模型应用到 New API 并回读",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("modelId", s_text()),
            FieldSpec::req("requestId", s_text()),
        ],
        true,
        true,
        true,
        &[],
    );
    add(
        "resolve_channel",
        "resource_resolve_channel",
        "POST",
        "/channels/:id/resolve",
        "处理具体模型的网关配置差异",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("modelId", s_text()),
            FieldSpec::req("choice", VSchema::Enum(vec!["external", "center"])),
            FieldSpec::req("requestId", s_text()),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "list_tasks",
        "resource_list_tasks",
        "GET",
        "/cron/tasks",
        "原调度层任务目录，不复制正文和投递配置",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "list_bookmark_imports",
        "resource_list_bookmark_imports",
        "GET",
        "/bookmark-imports",
        "书签新增渠道与自动导入失败队列",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "retry_bookmark_import",
        "resource_retry_bookmark_import",
        "POST",
        "/bookmark-imports/:id/retry",
        "重试新增书签的原生导入",
        vec![FieldSpec::req("id", s_text())],
        true,
        false,
        true,
        &[],
    );
    add(
        "tag_task",
        "resource_tag_task",
        "PATCH",
        "/cron/tasks/:id",
        "标记可用于渠道验证的 cron",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req(
                "changes",
                s_strict_obj(vec![FieldSpec::req(
                    "tags",
                    s_arr(VSchema::Enum(vec!["channel_test"]), None, Some(1)),
                )]),
            ),
        ],
        true,
        false,
        true,
        &[],
    );
    add(
        "list_channel_pools",
        "resource_list_channel_pools",
        "GET",
        "/cron/pools",
        "cron 可绑定的渠道池",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "create_channel_pool",
        "resource_create_channel_pool",
        "POST",
        "/cron/pools",
        "创建按优先级选择模型的渠道池",
        vec![FieldSpec::req("data", pool_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_channel_pool",
        "resource_update_channel_pool",
        "PATCH",
        "/cron/pools/:id",
        "修改渠道池范围、优先级和候选校验策略",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", pool_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    {
        let mut f = vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("source", s_text()),
            FieldSpec::req("taskId", s_text()),
        ];
        f.extend(listing_fields());
        add(
            "channel_pool_candidates",
            "resource_channel_pool_candidates",
            "GET",
            "/cron/pools/:id/candidates",
            "预览指定任务的渠道池候选及优先级，不发起调用",
            f,
            false,
            false,
            true,
            &[],
        );
    }
    add(
        "list_bindings",
        "resource_list_bindings",
        "GET",
        "/cron/bindings",
        "现有任务的资源绑定",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "list_task_runs",
        "resource_list_task_runs",
        "GET",
        "/cron/runs",
        "任务预览、验收与请求关联；不返回正文",
        listing_fields(),
        false,
        false,
        true,
        &[],
    );
    add(
        "create_binding",
        "resource_create_binding",
        "POST",
        "/cron/bindings",
        "绑定已有任务，不运行或恢复任务",
        vec![FieldSpec::req("data", binding_schema())],
        true,
        false,
        true,
        &[],
    );
    add(
        "update_binding",
        "resource_update_binding",
        "PATCH",
        "/cron/bindings/:id",
        "修改任务资源绑定，保留原计划",
        vec![
            FieldSpec::req("id", s_text()),
            FieldSpec::req("version", s_version()),
            FieldSpec::req("changes", binding_schema().patch_object()),
        ],
        true,
        false,
        true,
        &[],
    );
    v.insert(
        1,
        CapabilityMeta {
            id: "update_rp_connection",
            name: "resource_update_rp_connection",
            method: "PATCH",
            path: "/rp/connections/:id",
            description: "修改酒馆连接，独立保存选定模型",
            schema: rp_edit_fields(Some(FieldSpec::req("id", s_text()))),
            write: true,
            accepted: false,
            mcp: true,
            roles: &[],
        },
    );
    v
}

fn check_binding(store: &mut Store, raw: &Value) -> Result<Value, Problem> {
    if non_empty_str(raw, "poolId").is_some()
        && (non_empty_str(raw, "channelId").is_some() || non_empty_str(raw, "modelId").is_some())
    {
        return Err(Problem::new(400, "渠道池绑定不固定渠道或模型"));
    }
    let tref = raw.get("taskRef").cloned().unwrap_or_else(|| json!({}));
    let task = eval_task(store, &tref)?;
    let enabled = raw.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let val_only = raw
        .get("validationOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if enabled
        && (task.get("enabled").and_then(Value::as_bool) != Some(true)
            || task.get("supportsRunConfig").and_then(Value::as_bool) != Some(true)
            || task.get("supportsResult").and_then(Value::as_bool) != Some(true))
    {
        return Err(Problem::new(
            409,
            "任务尚未适配或原任务暂停，请先保存为停用绑定",
        ));
    }
    if enabled && val_only && task.get("supportsPreview").and_then(Value::as_bool) == Some(false) {
        return Err(Problem::new(
            409,
            "该任务不支持额外预览，请选择正常定时运行",
        ));
    }
    if enabled
        && !val_only
        && task
            .get("supportsScheduledRunConfig")
            .and_then(Value::as_bool)
            == Some(false)
    {
        return Err(Problem::new(
            409,
            "该任务目前仅支持验证预览，不能绑定正式运行",
        ));
    }
    let data = normalize_binding(store, raw)?;
    if non_empty_str(&data, "poolId").is_none() {
        let cid = str_field(&data, "channelId").unwrap_or("");
        let mid = str_field(&data, "modelId").unwrap_or("");
        let c = store.require("channel", cid)?;
        if let Some(blk) = task_block(&c, &task) {
            return Err(Problem::new(409, blk));
        }
        eval_offering(store, cid, mid)?;
    }
    Ok(data)
}

pub async fn execute_capability(
    cap: &CapabilityMeta,
    raw_input: &Value,
    auth: &AuthContext,
    store_mutex: &Arc<Mutex<Store>>,
    fetcher: &Arc<dyn Fetcher>,
    allow_gateway_writes: bool,
) -> Result<Value, Problem> {
    if !cap.roles.contains(&auth.role.as_str()) {
        authorize(auth, cap.write)?;
    }
    let a = cap.schema.parse(raw_input)?;

    // Async capabilities (those that perform upstream HTTP calls)
    match cap.id {
        "sync_preview" => {
            let id = str_field(&a, "id").unwrap_or("");
            let res = distribution_preview(store_mutex, fetcher.as_ref(), id).await?;
            return Ok(public_value(&res));
        }
        "sync_resolve" => {
            let id = str_field(&a, "id").unwrap_or("");
            let choice = str_field(&a, "choice").unwrap_or("");
            let res = distribution_resolve(store_mutex, fetcher.as_ref(), id, choice).await?;
            return Ok(public_value(&res));
        }
        "resolve_channel" => {
            let id = str_field(&a, "id").unwrap_or("");
            let mid = str_field(&a, "modelId").unwrap_or("");
            let choice = str_field(&a, "choice").unwrap_or("");
            let req_id = str_field(&a, "requestId").unwrap_or("");
            let oid = format!("{id}:{mid}");
            let o = {
                let mut store = store_mutex.lock().unwrap();
                let o = store.require("offering", &oid)?;
                if o.get("apply").and_then(|ap| str_field(ap, "state")) != Some("conflict") {
                    return Err(Problem::new(409, "当前没有待处理配置冲突"));
                }
                if choice == "center" {
                    let op = op_start(
                        &mut store,
                        "apply",
                        &json!({
                            "requestId": req_id,
                            "offeringId": oid,
                            "force": true,
                        }),
                    )?;
                    return Ok(public_value(&op));
                }
                o
            };
            let res = gw_accept_external(store_mutex, fetcher.as_ref(), &o).await?;
            return Ok(public_value(&res));
        }
        _ => {}
    }

    // Synchronous capabilities
    let mut store = store_mutex.lock().unwrap();
    let cur_opt = non_empty_str(&a, "cursor");
    let lim_opt = a.get("limit").and_then(Value::as_i64);

    let res: Value = match cap.id {
        "list_rp_connections" => {
            let mut r = rp_sync::list_connections(&mut store, auth)?;
            if let Some(cid) = non_empty_str(&a, "channelId") {
                if let Some(items) = r.get_mut("items").and_then(Value::as_array_mut) {
                    items.retain(|b| str_field(b, "channelId") == Some(cid));
                }
            }
            r
        }
        "update_rp_connection" => {
            let id = str_field(&a, "id").unwrap_or("");
            rp_sync::edit(&mut store, auth, id, &a)?
        }
        "capabilities" => {
            let p_en = policies(&store)
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let src_sync_en = list_sources(&store)
                .iter()
                .any(|s| s.get("syncEnabled").and_then(Value::as_bool) == Some(true));
            json!({
                "version": "2.0.0",
                "resources": true,
                "sourceSync": true,
                "configurationSync": true,
                "archiveReview": true,
                "mirrorTargets": ["notion", "chrome-bookmarks"],
                "connectorRole": "connector",
                "modelScan": true,
                "cronValidation": true,
                "gatewayWrites": allow_gateway_writes,
                "automationEnabled": p_en,
                "channelTags": tag_labels_json(),
                "channelUsages": usage_labels_json(),
                "archiveReasons": archive_labels_json(),
                "excludedSources": ["cpa"],
                "sourceSyncEnabled": src_sync_en,
                "migration": store.setting("migration:channel-tags-v1").unwrap_or(Value::Null),
                "legacyImport": store.setting("legacyImport").unwrap_or(Value::Null),
                "rpSyncVersion": 1,
                "mediaValidation": false,
            })
        }
        "overview" => overview(&store)?,
        "list_checkins" => list_checkins(
            &store,
            &CheckinQuery {
                cursor: cur_opt.map(String::from),
                limit: lim_opt,
                site_id: non_empty_str(&a, "siteId").map(String::from),
                start_date: non_empty_str(&a, "start_date").map(String::from),
                end_date: non_empty_str(&a, "end_date").map(String::from),
            },
        )?,
        "list_sites" => list_sites(
            &store,
            &SiteQuery {
                q: non_empty_str(&a, "q").map(String::from),
                cursor: cur_opt.map(String::from),
                limit: lim_opt,
                purpose: non_empty_str(&a, "purpose").map(String::from),
                usage: non_empty_str(&a, "usage").map(String::from),
                archive_reason: non_empty_str(&a, "archiveReason").map(String::from),
                status: non_empty_str(&a, "status").map(String::from),
                tag: non_empty_str(&a, "tag").map(String::from),
                capability: non_empty_str(&a, "capability").map(String::from),
                application: non_empty_str(&a, "application").map(String::from),
                recovery_state: non_empty_str(&a, "recoveryState").map(String::from),
            },
        )?,
        "bookmark_plan" => bookmark_plan(&store)?,
        "get_site" => site_detail(&store, str_field(&a, "id").unwrap_or(""), None)?,
        "list_models" => list_models(
            &store,
            &ModelQuery {
                q: non_empty_str(&a, "q").map(String::from),
                cursor: cur_opt.map(String::from),
                limit: lim_opt,
                purpose: non_empty_str(&a, "purpose").map(String::from),
                tag: non_empty_str(&a, "tag").map(String::from),
                capability: non_empty_str(&a, "capability").map(String::from),
                application: non_empty_str(&a, "application").map(String::from),
                availability: non_empty_str(&a, "availability").map(String::from),
                capability_class: non_empty_str(&a, "capabilityClass").map(String::from),
            },
        )?,
        "list_attention" => paginate(list_attention(&store), cur_opt, lim_opt)?,
        "update_attention" => {
            let id = str_field(&a, "id").unwrap_or("");
            let st = str_field(&a, "state").unwrap_or("open");
            store.set_setting(&format!("attention:{id}"), &json!({ "state": st }))?;
            json!({ "id": id, "state": st })
        }
        "history" => query_history(
            &store,
            &HistoryQuery {
                cursor: cur_opt.map(String::from),
                limit: lim_opt,
                site_id: non_empty_str(&a, "siteId").map(String::from),
                channel_id: non_empty_str(&a, "channelId").map(String::from),
                model_id: non_empty_str(&a, "modelId").map(String::from),
                from: non_empty_str(&a, "from").map(String::from),
                to: non_empty_str(&a, "to").map(String::from),
                kind: non_empty_str(&a, "kind").map(String::from),
            },
        )?,
        "create_site" => {
            let data = a.get("data").cloned().unwrap_or_else(|| json!({}));
            ensure_site(&mut store, &data, "manual")?
        }
        "create_account" => {
            let data = a.get("data").cloned().unwrap_or_else(|| json!({}));
            store.require("site", str_field(&data, "siteId").unwrap_or(""))?;
            let mut m = Map::new();
            m.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
            m.insert("balance".to_string(), Value::Null);
            m.insert("unit".to_string(), json!("待确认"));
            m.insert("quota".to_string(), json!("long"));
            m.insert("benefit".to_string(), json!({}));
            if let Some(dm) = data.as_object() {
                for (k, v) in dm {
                    m.insert(k.clone(), v.clone());
                }
            }
            store.put("account", Value::Object(m))?
        }
        "create_channel" => {
            let data = a.get("data").cloned().unwrap_or_else(|| json!({}));
            let created = create_channel(&mut store, &data)?;
            public_channel(&store, &created, None)
        }
        "update_site" | "update_account" | "update_channel" => {
            let kind = match cap.id {
                "update_site" => "site",
                "update_account" => "account",
                _ => "channel",
            };
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut changes = a
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(hdrs) = changes.get("headers").and_then(Value::as_array) {
                let norm = normalize_headers(hdrs).map_err(|e| Problem::new(400, e))?;
                changes.insert("headers".to_string(), Value::Array(norm));
            }
            update_resource(&mut store, kind, id, ver, &changes)?
        }
        "update_credential" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let key = str_field(&a, "key").unwrap_or("");
            save_credential(&mut store, id, ver, key)?
        }
        "credential_choices" => {
            let id = str_field(&a, "id").unwrap_or("");
            let items: Vec<Value> = credential_choices(&store, id)?
                .into_iter()
                .map(|mut x| {
                    if let Some(m) = x.as_object_mut() {
                        m.shift_remove("credentialId");
                    }
                    x
                })
                .collect();
            json!({ "items": items })
        }
        "select_credential" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let choice_id = str_field(&a, "choiceId").unwrap_or("");
            select_credential(&mut store, id, ver, choice_id)?
        }
        "channel_lifecycle" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let action = str_field(&a, "action").unwrap_or("");
            let reason = non_empty_str(&a, "reason");
            if action == "archive" && reason.is_none() {
                return Err(Problem::new(400, "请选择归档原因"));
            }
            let note = a.get("note").and_then(Value::as_str);
            let rec_en = a.get("recoveryEnabled").and_then(Value::as_bool);
            channel_lifecycle(&mut store, id, ver, action, reason, note, rec_en)?
        }
        "sync_targets" => json!({ "items": distribution_list(&store)? }),
        "sync_target_update" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let changes = a
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            distribution_save(&mut store, id, ver, &changes)?
        }
        "sync_target_credential" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let key = str_field(&a, "key").unwrap_or("");
            distribution_credential(&mut store, id, ver, key)?
        }
        "sync_confirm" => {
            let id = str_field(&a, "id").unwrap_or("");
            let pid = str_field(&a, "previewId").unwrap_or("");
            let sids: Option<Vec<String>> = a.get("subjectIds").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });
            distribution_confirm(&mut store, id, pid, sids.as_deref())?
        }
        "sync_jobs" => {
            let tgt = non_empty_str(&a, "target");
            let subj = non_empty_str(&a, "subject");
            json!({ "items": distribution_jobs(&store, tgt, subj)? })
        }
        "sync_diff" => distribution_diff(&store, str_field(&a, "id").unwrap_or(""))?,
        "sync_retry" => distribution_retry(&mut store, str_field(&a, "id").unwrap_or(""))?,
        "preview_changes" => {
            if str_field(&a, "action") == Some("purpose") && non_empty_str(&a, "purpose").is_none()
            {
                return Err(Problem::new(400, "请选择用途"));
            }
            preview_changes(&mut store, &a)?
        }
        "apply_changes" => {
            let id = str_field(&a, "id").unwrap_or("");
            let req_id = str_field(&a, "requestId").unwrap_or("");
            apply_changes(&mut store, id, req_id)?
        }
        "get_policies" => policies(&store),
        "update_policies" => {
            let old_p = policies(&store);
            let was_en = old_p.get("enabled").and_then(Value::as_bool) == Some(true);
            let mut next_p = old_p.as_object().cloned().unwrap_or_default();
            if let Some(ch) = a.get("changes").and_then(Value::as_object) {
                for (k, v) in ch {
                    next_p.insert(k.clone(), v.clone());
                }
            }
            let good = next_p.get("good").and_then(Value::as_f64).unwrap_or(95.0);
            let warn = next_p.get("warn").and_then(Value::as_f64).unwrap_or(80.0);
            if good < warn {
                return Err(Problem::new(400, "优先阈值不能低于常规阈值"));
            }
            let now_en = next_p.get("enabled").and_then(Value::as_bool) == Some(true);
            if now_en && !was_en {
                for c in store.list("channel") {
                    if auto_scope(&store, &c) {
                        let ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
                        let mut cm = c.as_object().cloned().unwrap_or_default();
                        cm.insert("mode".to_string(), json!("auto"));
                        cm.insert("version".to_string(), json!(ver + 1));
                        store.put("channel", Value::Object(cm))?;
                    }
                }
            }
            let next_val = Value::Object(next_p);
            store.set_setting("maintenancePolicy", &next_val)?;
            distribution_reconcile(&mut store, Some("newapi"))?;
            next_val
        }
        "list_sources" => json!({ "items": list_sources(&store) }),
        "check_source" => op_start(
            &mut store,
            "check",
            &json!({
                "requestId": a.get("requestId"),
                "sourceId": a.get("id"),
            }),
        )?,
        "preview_source" => op_start(
            &mut store,
            "preview",
            &json!({
                "requestId": a.get("requestId"),
                "sourceId": a.get("id"),
            }),
        )?,
        "create_source" => {
            let data = a
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            save_source(&mut store, &data, None, None)?
        }
        "update_source" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let changes = a
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            save_source(&mut store, &changes, Some(id), Some(ver))?
        }
        "source_credential" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let key = str_field(&a, "key").unwrap_or("");
            let s = get_source(&store, id)?;
            let s_ver = s.get("version").and_then(Value::as_i64).unwrap_or(1);
            if s_ver != ver {
                return Err(Problem::version_conflict("来源已更新", s_ver));
            }
            let cid = store.secret(key, non_empty_str(&s, "credentialId"))?;
            let mut ch = Map::new();
            ch.insert("credentialId".to_string(), json!(cid));
            ch.insert("version".to_string(), json!(ver + 1));
            update_source(&mut store, id, &ch)?;
            list_sources(&store)
                .into_iter()
                .find(|x| str_field(x, "id") == Some(id))
                .ok_or_else(|| Problem::internal("来源保存后读取失败"))?
        }
        "get_operation" => store.require("operation", str_field(&a, "id").unwrap_or(""))?,
        "list_evaluations" => {
            let cid = non_empty_str(&a, "channelId");
            let mid = non_empty_str(&a, "modelId");
            let mut list = historical_evaluations(&store, cid, mid, None);
            for o in store.list_operations_where(
                "AND json_extract(data,'$.kind')='evaluate' ORDER BY rowid",
                &[],
            ) {
                let inp = o.get("input");
                if cid.is_some_and(|c| inp.and_then(|i| str_field(i, "channelId")) != Some(c)) {
                    continue;
                }
                if mid.is_some_and(|m| inp.and_then(|i| str_field(i, "modelId")) != Some(m)) {
                    continue;
                }
                let mut om = o.as_object().cloned().unwrap_or_default();
                om.insert("origin".to_string(), json!("current"));
                list.push(Value::Object(om));
            }
            paginate(list, cur_opt, lim_opt)?
        }
        "list_operations" => {
            let offset: i64 = cur_opt
                .unwrap_or("0")
                .parse()
                .map_err(|_| Problem::new(400, "分页参数不合法"))?;
            let size = lim_opt.unwrap_or(50);
            if offset < 0 || !(1..=200).contains(&size) {
                return Err(Problem::new(400, "分页参数不合法"));
            }
            let mut clause = String::new();
            let mut args: Vec<String> = Vec::new();
            if let Some(st) = non_empty_str(&a, "state") {
                clause.push_str(" AND json_extract(data,'$.state')=?");
                args.push(st.to_string());
            }
            if let Some(kd) = non_empty_str(&a, "kind") {
                clause.push_str(" AND json_extract(data,'$.kind')=?");
                args.push(kd.to_string());
            }
            clause.push_str(&format!(
                " ORDER BY rowid DESC LIMIT {} OFFSET {}",
                size + 1,
                offset
            ));
            let sql_refs: Vec<&dyn rusqlite::ToSql> =
                args.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let mut rows = store.list_operations_where(&clause, &sql_refs);
            let has_more = rows.len() > size as usize;
            if has_more {
                rows.truncate(size as usize);
            }
            let next_cursor = if has_more {
                Value::String((offset + size).to_string())
            } else {
                Value::Null
            };
            json!({
                "items": rows,
                "nextCursor": next_cursor,
            })
        }
        "sync_source" => {
            let mut inp = a.as_object().cloned().unwrap_or_default();
            if let Some(id_val) = inp.shift_remove("id") {
                inp.insert("sourceId".to_string(), id_val);
            }
            op_start(&mut store, "sync", &Value::Object(inp))?
        }
        "maintenance_status" => maint_summary(&store, allow_gateway_writes),
        "maintain_channels" => op_start(&mut store, "maintain", &a)?,
        "scan_models" => op_start(&mut store, "scan", &a)?,
        "scan_candidates" => {
            let id = str_field(&a, "id").unwrap_or("");
            json!({ "items": scan_candidates(&store, id)? })
        }
        "evaluate" => {
            let cid = str_field(&a, "channelId").unwrap_or("");
            let mid = str_field(&a, "modelId").unwrap_or("");
            eval_offering(&mut store, cid, mid)?;
            let mut inp = a.as_object().cloned().unwrap_or_default();
            if inp.get("taskRef").is_none() {
                let c = store.require("channel", cid)?;
                if let Some(bound) = maint_task_for(&store, &c, Some(mid)) {
                    if let Some(tr) = bound.get("taskRef") {
                        inp.insert("taskRef".to_string(), tr.clone());
                    }
                    if let Some(bid) = bound.get("id").filter(|v| !v.is_null()) {
                        inp.insert("bindingId".to_string(), bid.clone());
                    }
                    let val_only =
                        bound.get("validationOnly").and_then(Value::as_bool) == Some(true);
                    inp.insert(
                        "executionMode".to_string(),
                        json!(if val_only { "preview" } else { "scheduled" }),
                    );
                }
            }
            op_start(&mut store, "evaluate", &Value::Object(inp))?
        }
        "apply_channel" => {
            let id = str_field(&a, "id").unwrap_or("");
            let mid = str_field(&a, "modelId").unwrap_or("");
            op_start(
                &mut store,
                "apply",
                &json!({
                    "requestId": a.get("requestId"),
                    "offeringId": format!("{id}:{mid}"),
                }),
            )?
        }
        "list_tasks" => paginate(store.list("task"), cur_opt, lim_opt)?,
        "list_bookmark_imports" => {
            let mut rows = store.list("bookmark-import");
            rows.reverse();
            paginate(rows, cur_opt, lim_opt)?
        }
        "retry_bookmark_import" => {
            let id = str_field(&a, "id").unwrap_or("");
            let job = store.require("bookmark-import", id)?;
            if str_field(&job, "state") == Some("model_running") {
                return Err(Problem::new(409, "模型任务正在执行，请等待本轮结果"));
            }
            let ver = job.get("version").and_then(Value::as_i64).unwrap_or(1);
            let has_recipe = job.get("recipe").is_some_and(|v| !v.is_null());
            let mut jm = job.as_object().cloned().unwrap_or_default();
            jm.insert(
                "state".to_string(),
                json!(if has_recipe {
                    "recipe_ready"
                } else {
                    "pending_native"
                }),
            );
            jm.insert("reason".to_string(), Value::Null);
            jm.insert("nextAttemptAt".to_string(), Value::Null);
            jm.insert("version".to_string(), json!(ver + 1));
            store.put("bookmark-import", Value::Object(jm))?
        }
        "tag_task" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let changes = a
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            store.update("task", id, ver, &changes)?
        }
        "list_channel_pools" => paginate(store.list("channelPool"), cur_opt, lim_opt)?,
        "create_channel_pool" => {
            let data = a.get("data").cloned().unwrap_or_else(|| json!({}));
            let valid = validate_pool(&store, &data)?;
            let mut pm = valid.as_object().cloned().unwrap_or_default();
            pm.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
            store.put("channelPool", Value::Object(pm))?
        }
        "update_channel_pool" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let changes = a
                .get("changes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut next = store
                .require("channelPool", id)?
                .as_object()
                .cloned()
                .unwrap_or_default();
            for (k, v) in &changes {
                next.insert(k.clone(), v.clone());
            }
            validate_pool(&store, &Value::Object(next))?;
            store.update("channelPool", id, ver, &changes)?
        }
        "channel_pool_candidates" => {
            let id = str_field(&a, "id").unwrap_or("");
            let src = str_field(&a, "source").unwrap_or("");
            let tid = str_field(&a, "taskId").unwrap_or("");
            let pool = store.require("channelPool", id)?;
            let task = eval_task(&store, &json!({ "source": src, "id": tid }))?;
            let rows = pool_candidates(&store, &pool, &task, &[], Utc::now().timestamp_millis());
            paginate(rows, cur_opt, lim_opt)?
        }
        "list_bindings" => paginate(store.list("binding"), cur_opt, lim_opt)?,
        "list_task_runs" => {
            let mut rows = store.list("run");
            rows.reverse();
            paginate(rows, cur_opt, lim_opt)?
        }
        "create_binding" => {
            let raw = a.get("data").cloned().unwrap_or_else(|| json!({}));
            let data = check_binding(&mut store, &raw)?;
            let d_src = data.get("taskRef").and_then(|tr| str_field(tr, "source"));
            let d_tid = data.get("taskRef").and_then(|tr| str_field(tr, "id"));
            let d_val = data
                .get("validationOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let d_has_pool = non_empty_str(&data, "poolId").is_some();
            let d_cid = str_field(&data, "channelId");
            let d_mid = str_field(&data, "modelId");

            let existing = store.list("binding").into_iter().find(|b| {
                b.get("taskRef").and_then(|tr| str_field(tr, "source")) == d_src
                    && b.get("taskRef").and_then(|tr| str_field(tr, "id")) == d_tid
                    && b.get("validationOnly").and_then(Value::as_bool).unwrap_or(false) == d_val
                    && if d_has_pool {
                        true
                    } else {
                        non_empty_str(b, "poolId").is_none()
                            && str_field(b, "channelId") == d_cid
                            && str_field(b, "modelId") == d_mid
                    }
            });

            if let Some(ex) = existing {
                let ex_id = str_field(&ex, "id").unwrap_or("").to_string();
                let ex_ver = ex.get("version").and_then(Value::as_i64).unwrap_or(1);
                let dm = data.as_object().cloned().unwrap_or_default();
                store.update("binding", &ex_id, ex_ver, &dm)?
            } else {
                let mut bm = data.as_object().cloned().unwrap_or_default();
                bm.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
                store.put("binding", Value::Object(bm))?
            }
        }
        "update_binding" => {
            let id = str_field(&a, "id").unwrap_or("");
            let ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
            let old = store.require("binding", id)?;
            let old_ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut merged = old.as_object().cloned().unwrap_or_default();
            merged.shift_remove("id");
            merged.shift_remove("version");
            let change_keys: Vec<String> = a
                .get("changes")
                .and_then(Value::as_object)
                .map(|ch| {
                    for (k, v) in ch {
                        merged.insert(k.clone(), v.clone());
                    }
                    ch.keys().cloned().collect()
                })
                .unwrap_or_default();
            let checked = check_binding(&mut store, &Value::Object(merged))?;
            if old_ver != ver {
                return Err(Problem::version_conflict(
                    "资料已被修改，请读取最新版本",
                    old_ver,
                ));
            }
            let mut next_map = checked.as_object().cloned().unwrap_or_default();
            next_map.insert("id".to_string(), json!(id));
            next_map.insert("version".to_string(), json!(ver + 1));
            let saved = store.put("binding", Value::Object(next_map))?;
            store.action(
                id,
                &json!({
                    "kind": "binding",
                    "fields": change_keys,
                    "result": "saved",
                }),
            )?;
            saved
        }
        _ => return Err(Problem::new(404, "未找到对应能力")),
    };

    Ok(public_value(&res))
}

// --- Stateless MCP Streamable HTTP JSON-RPC (mcp.mjs) ---

fn mcp_tool_schemas() -> &'static HashMap<String, (Value, Value)> {
    static SCHEMAS: OnceLock<HashMap<String, (Value, Value)>> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let mut map = HashMap::new();
        let Ok(spec) = serde_json::from_str::<Value>(crate::OPENAPI_SPEC) else {
            return map;
        };
        let Some(paths) = spec.get("paths").and_then(Value::as_object) else {
            return map;
        };
        for methods in paths.values() {
            let Some(m_obj) = methods.as_object() else {
                continue;
            };
            for op in m_obj.values() {
                let Some(op_id) = str_field(op, "operationId") else {
                    continue;
                };
                if !op_id.starts_with("resource_") {
                    continue;
                }
                let mut props = Map::new();
                let mut req_list: Vec<String> = Vec::new();
                if let Some(params) = op.get("parameters").and_then(Value::as_array) {
                    for p in params {
                        if let (Some(n), Some(sch)) = (str_field(p, "name"), p.get("schema")) {
                            let mut clean_sch = sch.clone();
                            if let Some(sm) = clean_sch.as_object_mut() {
                                sm.shift_remove("$schema");
                            }
                            props.insert(n.to_string(), clean_sch);
                            if p.get("required").and_then(Value::as_bool) == Some(true) {
                                req_list.push(n.to_string());
                            }
                        }
                    }
                }
                if let Some(rb_sch) = op
                    .get("requestBody")
                    .and_then(|rb| rb.get("content"))
                    .and_then(|c| c.get("application/json"))
                    .and_then(|aj| aj.get("schema"))
                {
                    if let Some(rb_props) = rb_sch.get("properties").and_then(Value::as_object) {
                        for (k, v) in rb_props {
                            props.insert(k.clone(), v.clone());
                        }
                    }
                    if let Some(rb_req) = rb_sch.get("required").and_then(Value::as_array) {
                        for r in rb_req {
                            if let Some(rs) = r.as_str() {
                                if !req_list.iter().any(|x| x == rs) {
                                    req_list.push(rs.to_string());
                                }
                            }
                        }
                    }
                }
                let mut in_schema = Map::new();
                in_schema.insert("type".to_string(), json!("object"));
                in_schema.insert("properties".to_string(), Value::Object(props));
                if !req_list.is_empty() {
                    in_schema.insert("required".to_string(), json!(req_list));
                }
                in_schema.insert("additionalProperties".to_string(), json!(false));

                let resp_sch = op
                    .get("responses")
                    .and_then(|r| r.get("200").or_else(|| r.get("202")))
                    .and_then(|r| r.get("content"))
                    .and_then(|c| c.get("application/json"))
                    .and_then(|aj| aj.get("schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "additionalProperties": true }));
                let out_schema = json!({
                    "type": "object",
                    "properties": { "result": resp_sch },
                    "required": ["result"],
                });
                map.insert(op_id.to_string(), (Value::Object(in_schema), out_schema));
            }
        }
        map
    })
}

const SUPPORTED_MCP_VERSIONS: &[&str] = &[
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

pub async fn mcp_handle(
    auth: &AuthContext,
    protocol_version_hdr: Option<&str>,
    accept_hdr: Option<&str>,
    body: &Value,
    store_mutex: &Arc<Mutex<Store>>,
    fetcher: &Arc<dyn Fetcher>,
    allow_gateway_writes: bool,
) -> Result<(u16, Option<Value>), Problem> {
    authorize(auth, false)?;

    if let Some(ver) = protocol_version_hdr.filter(|s| !s.is_empty()) {
        if !SUPPORTED_MCP_VERSIONS.contains(&ver) {
            return Ok((
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "error": {
                        "code": -32600,
                        "message": format!("Unsupported MCP-Protocol-Version: {ver}"),
                    },
                    "id": null,
                })),
            ));
        }
    }
    if let Some(acc) = accept_hdr.filter(|s| !s.is_empty()) {
        if !acc.contains("application/json") && !acc.contains("*/*") {
            return Ok((
                406,
                Some(json!({
                    "jsonrpc": "2.0",
                    "error": {
                        "code": -32000,
                        "message": "Not Acceptable: Client must accept application/json",
                    },
                    "id": null,
                })),
            ));
        }
    }

    let Some(req_obj) = body.as_object() else {
        return Ok((
            400,
            Some(json!({
                "jsonrpc": "2.0",
                "error": { "code": -32600, "message": "Invalid JSON-RPC request" },
                "id": null,
            })),
        ));
    };

    let id_opt = req_obj.get("id").cloned();
    let method = req_obj
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("");
    let params = req_obj
        .get("params")
        .cloned()
        .unwrap_or_else(|| json!({}));

    if id_opt.is_none() || method.starts_with("notifications/") {
        return Ok((202, None));
    }
    let id = id_opt.unwrap_or(Value::Null);
    let can_write = matches!(auth.role.as_str(), "admin" | "manage");

    match method {
        "initialize" => {
            let req_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| SUPPORTED_MCP_VERSIONS.contains(v))
                .unwrap_or("2025-06-18");
            Ok((
                200,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": req_ver,
                        "capabilities": {
                            "tools": { "listChanged": true }
                        },
                        "serverInfo": {
                            "name": "ai-resource-center",
                            "version": "2.0.0",
                        },
                    },
                })),
            ))
        }
        "ping" => Ok((
            200,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {},
            })),
        )),
        "tools/list" => {
            let schemas = mcp_tool_schemas();
            let tools: Vec<Value> = all_capabilities()
                .iter()
                .filter(|c| c.mcp && (!c.write || can_write))
                .map(|c| {
                    let (in_sch, out_sch) = schemas.get(c.name).cloned().unwrap_or_else(|| {
                        (
                            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
                            json!({ "type": "object", "properties": { "result": {} }, "required": ["result"] }),
                        )
                    });
                    json!({
                        "name": c.name,
                        "description": c.description,
                        "inputSchema": in_sch,
                        "outputSchema": out_sch,
                        "annotations": {
                            "readOnlyHint": !c.write,
                            "destructiveHint": c.write,
                            "openWorldHint": c.accepted,
                        },
                    })
                })
                .collect();
            Ok((
                200,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": tools },
                })),
            ))
        }
        "tools/call" => {
            let tool_name = str_field(&params, "name").unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(cap) = all_capabilities()
                .iter()
                .find(|c| c.name == tool_name && c.mcp && (!c.write || can_write))
            else {
                return Ok((
                    200,
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32602,
                            "message": format!("Tool {tool_name} not found"),
                        },
                    })),
                ));
            };

            let call_res = async {
                authorize(auth, cap.write)?;
                execute_capability(
                    cap,
                    &args,
                    auth,
                    store_mutex,
                    fetcher,
                    allow_gateway_writes,
                )
                .await
            }
            .await;

            match call_res {
                Ok(result) => {
                    let text = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
                    Ok((
                        200,
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "structuredContent": { "result": result },
                            },
                        })),
                    ))
                }
                Err(err) => {
                    let msg = err.formatted_message();
                    let code = if err.code.is_empty() {
                        "operation_failed".to_string()
                    } else {
                        err.code.clone()
                    };
                    let mut res_obj = Map::new();
                    res_obj.insert("code".to_string(), json!(code));
                    res_obj.insert("message".to_string(), json!(msg));
                    if let Some(ref d) = err.details {
                        let clean = public_value(d);
                        if !clean.is_null() {
                            res_obj.insert("details".to_string(), clean);
                        }
                    }
                    Ok((
                        200,
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": msg }],
                                "structuredContent": { "result": Value::Object(res_obj) },
                            },
                        })),
                    ))
                }
            }
        }
        _ => Ok((
            200,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {method}"),
                },
            })),
        )),
    }
}
