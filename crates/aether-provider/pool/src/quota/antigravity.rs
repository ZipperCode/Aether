// Quota-family selection adapted from OmniRoute PR #18026, revision
// 848f2573cf3d32a91f93bacf5b4ab3148dffa1c6:
// open-sse/services/antigravityQuotaFamily.ts and usage/antigravityWeeklyQuota.ts.
// MIT License
// Copyright (c) 2026 diegosouzapw
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use aether_data_contracts::repository::provider_catalog::StoredProviderCatalogKey;
use serde_json::{Map, Value};

use super::{
    provider_pool_authoritative_model_maps, provider_pool_current_unix_secs,
    provider_pool_json_bool, provider_pool_quota_window_is_exhausted,
    provider_pool_reset_deadline_elapsed, provider_pool_timestamp_unix_secs,
    provider_pool_window_explicitly_matches_model, provider_pool_window_has_explicit_model,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuotaFamily {
    Argon,
    Gemini,
    ThirdParty,
}

fn contains_ascii(value: &str, needle: &str) -> bool {
    value
        .as_bytes()
        .windows(needle.len())
        .any(|part| part.eq_ignore_ascii_case(needle.as_bytes()))
}

fn quota_family(value: &str) -> Option<QuotaFamily> {
    // Argon 必须先于 Gemini 识别；仅解释额度归属，不生成模型或改写请求模型。
    if contains_ascii(value, "argon")
        || ["gemini-4", "gemini_4", "gemini 4"]
            .iter()
            .any(|name| contains_ascii(value, name))
    {
        Some(QuotaFamily::Argon)
    } else if contains_ascii(value, "gemini") {
        Some(QuotaFamily::Gemini)
    } else if ["claude", "cloud-", "anthropic", "gpt", "3p"]
        .iter()
        .any(|name| contains_ascii(value, name))
    {
        Some(QuotaFamily::ThirdParty)
    } else {
        None
    }
}

fn group_family(group: &Map<String, Value>) -> Option<QuotaFamily> {
    let labels = ["display_name", "group_id"]
        .into_iter()
        .filter_map(|field| group.get(field).and_then(Value::as_str));
    let bucket_labels = group
        .get("buckets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|bucket| {
            ["bucket_id", "display_name"]
                .into_iter()
                .filter_map(move |field| bucket.get(field).and_then(Value::as_str))
        });
    let mut family = None;
    for label in labels.chain(bucket_labels) {
        match quota_family(label) {
            Some(QuotaFamily::Argon) => return Some(QuotaFamily::Argon),
            Some(candidate) if family.is_none() => family = Some(candidate),
            _ => {}
        }
    }
    family
}

pub(super) fn model_quota_exhausted(key: &StoredProviderCatalogKey, model: &str) -> bool {
    let model = model.trim();
    if model.is_empty() {
        return false;
    }
    let Some(bucket) = key
        .upstream_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("antigravity"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let Some(groups) = bucket.get("quota_groups").and_then(Value::as_array) else {
        return false;
    };
    // 归属只从本账号精确模型读取；没有显式归属的窗口仍沿用原有族判断。
    let group_id = provider_pool_authoritative_model_maps(bucket, true)
        .next()
        .and_then(|models| {
            models.get(model).or_else(|| {
                models
                    .iter()
                    .find_map(|(id, entry)| id.trim().eq_ignore_ascii_case(model).then_some(entry))
            })
        })
        .and_then(|entry| entry.get("quota_group"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let matches_group = |group: &Map<String, Value>| {
        group_id.is_some_and(|id| {
            group.get("group_id").and_then(Value::as_str) == Some(id)
                || group.get("quota_group").and_then(Value::as_str) == Some(id)
        })
    };
    let attributed = group_id.is_some()
        && groups
            .iter()
            .filter_map(Value::as_object)
            .any(matches_group);
    let mut family = quota_family(model.rsplit('/').next().unwrap_or(model));
    // 复刻参考实现的缺组回退：独立 Argon 组存在时永远选它，耗尽不能借 Gemini 额度。
    if family == Some(QuotaFamily::Argon)
        && !groups.iter().filter_map(Value::as_object).any(|group| {
            group_family(group) == Some(QuotaFamily::Argon)
                && (!provider_pool_window_has_explicit_model(group)
                    || provider_pool_window_explicitly_matches_model(group, model, true))
        })
    {
        family = Some(QuotaFamily::Gemini);
    }
    let observed_at = provider_pool_timestamp_unix_secs(bucket.get("quota_groups_updated_at"))
        .or_else(|| provider_pool_timestamp_unix_secs(bucket.get("updated_at")));
    let now = provider_pool_current_unix_secs();
    groups
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|group| {
            let applies = if provider_pool_window_has_explicit_model(group) {
                provider_pool_window_explicitly_matches_model(group, model, true)
            } else if attributed {
                matches_group(group)
            } else {
                family.is_some() && group_family(group) == family
            };
            group
                .get("buckets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .filter(move |window| {
                    if provider_pool_window_has_explicit_model(window) {
                        provider_pool_window_explicitly_matches_model(window, model, true)
                    } else {
                        applies
                    }
                })
        })
        .any(|window| {
            // reset 只解除耗尽，不解除显式禁用；禁用标志不需要另有用量观测。
            provider_pool_json_bool(window.get("disabled")) == Some(true)
                || provider_pool_json_bool(window.get("is_included")) == Some(false)
                || (provider_pool_quota_window_is_exhausted(window)
                    && !now.is_some_and(|now| {
                        provider_pool_reset_deadline_elapsed(window, observed_at, now)
                    }))
        })
}
