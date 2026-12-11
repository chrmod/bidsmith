use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::api::diff::{Action, DiffReport};
use crate::commands::export::{
    ExportInput, JsonAd, JsonAdGroup, JsonAdGroupAd, JsonAdGroupAsset, JsonAdGroupCriterion,
    JsonBudget, JsonCallAsset, JsonCallToActionAsset, JsonCalloutAsset, JsonCampaign,
    JsonCampaignAsset,
    JsonAudience, JsonCampaignCriterion, JsonCampaignSharedSet, JsonChannelControls,
    JsonConversionAction,
    JsonCriterion, JsonCustomAudience, JsonCustomParameter, JsonCustomerAsset,
    JsonGroupedAudience,
    JsonDemandGenVideoResponsiveAd, JsonResponsiveSearchAd, JsonRsaAsset, JsonSharedSet,
    JsonSitelinkAsset, JsonStructuredSnippetAsset, JsonTargetingSetting, JsonYoutubeVideoAsset,
};

pub struct PlanOperation {
    pub address: String,
    #[allow(dead_code)]
    pub kind: &'static str,
}

pub struct PlanBody {
    pub body: Value,
    pub operations: Vec<PlanOperation>,
    /// Addresses left out of the batch because they reference a custom audience
    /// this run has not created yet — only reachable under `validateOnly`, see
    /// [`build_custom_audience_mutate`].
    pub deferred: Vec<String>,
}

/// A mutation that cannot ride in `GoogleAdsService.Mutate` and needs its own
/// service endpoint.
pub struct ServiceMutation {
    pub endpoint: &'static str,
    pub label: &'static str,
    pub body: Value,
    pub operations: Vec<PlanOperation>,
}

pub struct PlanBuildError {
    pub address: String,
    pub message: String,
}

/// `CustomAudienceOperation` is not a member of `MutateOperation`, so custom
/// audiences go to `CustomAudienceService.MutateCustomAudiences` in a call of
/// their own that has to land before the criteria targeting them (issue #105).
/// That service takes no temp resource names, which is why the create bodies
/// carry none and the batch below waits on the real names this call returns.
pub fn build_custom_audience_mutate(
    input: &ExportInput,
    report: &DiffReport,
    validate_only: bool,
) -> Option<ServiceMutation> {
    let customer_id = input.customer_id.as_str();
    let mut actions: HashMap<&str, &Action> = HashMap::new();
    for d in &report.diffs {
        if d.kind == "custom_audience" {
            actions.insert(d.address.as_str(), &d.action);
        }
    }

    let mut operations: Vec<PlanOperation> = Vec::new();
    let mut ops: Vec<Value> = Vec::new();
    for a in &input.custom_audiences {
        match actions.get(a.id.as_str()) {
            Some(Action::Create) => {
                ops.push(json!({ "create": custom_audience_create(a) }));
            }
            Some(Action::Update { live_id, changed_fields }) => {
                let rn = format!("customers/{customer_id}/customAudiences/{live_id}");
                let fields = crate::api::diff::field_names(changed_fields);
                ops.push(json!({
                    "update": custom_audience_update_body(a, &rn, &fields),
                    "updateMask": fields.join(","),
                }));
            }
            _ => continue,
        }
        operations.push(PlanOperation { address: a.id.clone(), kind: "custom_audience" });
    }
    if ops.is_empty() {
        return None;
    }
    Some(ServiceMutation {
        endpoint: "customAudiences:mutate",
        label: "custom audiences",
        body: json!({ "operations": ops, "validateOnly": validate_only }),
        operations,
    })
}

pub fn build_mutate_with_diff(
    input: &ExportInput,
    report: &DiffReport,
    validate_only: bool,
    created_custom_audiences: &HashMap<String, String>,
) -> Result<PlanBody, Vec<PlanBuildError>> {
    let customer_id = input.customer_id.as_str();
    let mut refs: HashMap<String, String> = HashMap::new();
    let mut next: i32 = -1;
    let mut create_set: HashSet<String> = HashSet::new();

    let mut update_set: HashMap<String, Vec<String>> = HashMap::new();

    // Build resource_name refs for every declared address: matched (NoOp or
    // Update) resources get the real live resource_name; Create resources
    // get a temp negative id (composite where the API demands a parent~child
    // format).
    for d in &report.diffs {
        let segment = match d.kind {
            "campaign_budget" => "campaignBudgets",
            "campaign" => "campaigns",
            "ad_group" => "adGroups",
            "ad_group_ad" => "adGroupAds",
            "ad_group_criterion" => "adGroupCriteria",
            "campaign_criterion" => "campaignCriteria",
            "conversion_action" => "conversionActions",
            "call_asset" => "assets",
            "sitelink_asset" => "assets",
            "callout_asset" => "assets",
            "structured_snippet_asset" => "assets",
            "youtube_video_asset" => "assets",
            "image_asset" => "assets",
            "call_to_action_asset" => "assets",
            "customer_asset" => "customerAssets",
            "campaign_asset" => "campaignAssets",
            "ad_group_asset" => "adGroupAssets",
            "shared_set" => "sharedSets",
            "shared_criterion" => "sharedCriteria",
            "campaign_shared_set" => "campaignSharedSets",
            "custom_audience" => "customAudiences",
            "audience" => "audiences",
            _ => continue,
        };
        if let Some(live_id) = d.action.live_id() {
            refs.insert(
                d.address.clone(),
                format!("customers/{customer_id}/{segment}/{live_id}"),
            );
            if let Action::Update { changed_fields, .. } = &d.action {
                update_set.insert(d.address.clone(), crate::api::diff::field_names(changed_fields));
            }
        } else {
            create_set.insert(d.address.clone());
            // A custom audience is created by its own service before this batch
            // is built; it has a real resource name or none at all (a
            // `validateOnly` run creates nothing), never a temp id.
            if d.kind == "custom_audience" {
                if let Some(rn) = created_custom_audiences.get(&d.address) {
                    refs.insert(d.address.clone(), rn.clone());
                }
                continue;
            }
            let rn = match d.kind {
                "ad_group_ad" => {
                    let parent_addr = input
                        .ad_group_ads
                        .iter()
                        .find(|a| a.id == d.address)
                        .map(|a| a.ad_group.as_str())
                        .unwrap_or("");
                    composite_rn(customer_id, segment, &refs, parent_addr, next)
                }
                "ad_group_criterion" => {
                    let parent_addr = input
                        .ad_group_criteria
                        .iter()
                        .find(|c| c.id == d.address)
                        .map(|c| c.ad_group.as_str())
                        .unwrap_or("");
                    composite_rn(customer_id, segment, &refs, parent_addr, next)
                }
                "campaign_shared_set" => {
                    let css = input
                        .campaign_shared_sets
                        .iter()
                        .find(|c| c.id == d.address);
                    let parent_addr = css.map(|c| c.campaign.as_str()).unwrap_or("");
                    let parent_id = if parent_addr.starts_with("customers/") {
                        parent_addr.rsplit('/').next().unwrap_or("0").to_string()
                    } else {
                        refs.get(parent_addr)
                            .and_then(|rn| rn.rsplit('/').next())
                            .unwrap_or("0")
                            .to_string()
                    };
                    let set_addr = css.map(|c| c.shared_set.as_str()).unwrap_or("");
                    let set_id = if set_addr.starts_with("customers/") {
                        set_addr.rsplit('/').next().unwrap_or("0").to_string()
                    } else {
                        refs.get(set_addr)
                            .and_then(|rn| rn.rsplit('/').next())
                            .unwrap_or("0")
                            .to_string()
                    };
                    format!(
                        "customers/{customer_id}/{segment}/{parent_id}~{set_id}"
                    )
                }
                "shared_criterion" => {
                    let sc = input
                        .shared_criteria
                        .iter()
                        .find(|c| c.id == d.address);
                    let set_addr = sc.map(|c| c.shared_set.as_str()).unwrap_or("");
                    let set_id = if set_addr.starts_with("customers/") {
                        set_addr.rsplit('/').next().unwrap_or("0").to_string()
                    } else {
                        refs.get(set_addr)
                            .and_then(|rn| rn.rsplit('/').next())
                            .unwrap_or("0")
                            .to_string()
                    };
                    format!(
                        "customers/{customer_id}/{segment}/{set_id}~{next}"
                    )
                }
                "campaign_asset" => {
                    let ca = input.campaign_assets.iter().find(|c| c.id == d.address);
                    let parent_id = ca
                        .map(|c| id_from_ref(&refs, &c.campaign))
                        .unwrap_or_else(|| "0".to_string());
                    let asset_id = ca
                        .map(|c| id_from_ref(&refs, &c.asset))
                        .unwrap_or_else(|| "0".to_string());
                    let field_type = ca.map(|c| c.field_type.as_str()).unwrap_or("");
                    format!(
                        "customers/{customer_id}/{segment}/{parent_id}~{asset_id}~{field_type}"
                    )
                }
                "ad_group_asset" => {
                    let ga = input.ad_group_assets.iter().find(|c| c.id == d.address);
                    let parent_id = ga
                        .map(|c| id_from_ref(&refs, &c.ad_group))
                        .unwrap_or_else(|| "0".to_string());
                    let asset_id = ga
                        .map(|c| id_from_ref(&refs, &c.asset))
                        .unwrap_or_else(|| "0".to_string());
                    let field_type = ga.map(|c| c.field_type.as_str()).unwrap_or("");
                    format!(
                        "customers/{customer_id}/{segment}/{parent_id}~{asset_id}~{field_type}"
                    )
                }
                _ => temp_rn(customer_id, segment, next),
            };
            refs.insert(d.address.clone(), rn);
            next -= 1;
        }
    }

    // Addresses this run cannot name: a custom audience is created by its own
    // service, which under `validateOnly` returns errors but no results — and a
    // grouped audience holding one as a segment inherits the wait. Whatever
    // references them is held out of the batch and reported as `deferred`
    // rather than sunk with a resource-not-found.
    let mut pending: HashSet<String> = HashSet::new();
    for d in &report.diffs {
        if d.kind == "custom_audience"
            && create_set.contains(&d.address)
            && !refs.contains_key(&d.address)
        {
            pending.insert(d.address.clone());
        }
    }
    for a in &input.audiences {
        if a.segments.iter().any(|s| {
            matches!(s.payload(), Some(("custom_audience", _, _, v)) if pending.contains(v))
        }) {
            pending.insert(a.id.clone());
        }
    }

    // Now emit CREATE operations only for resources marked Create.
    let mut errors: Vec<PlanBuildError> = Vec::new();
    let mut operations: Vec<PlanOperation> = Vec::new();
    let mut mutate_ops: Vec<Value> = Vec::new();
    let mut deferred: Vec<String> = Vec::new();

    // Removes go first, before any create. Replacing an immutable resource
    // (an RSA copy edit) is a destroy of the old body plus a create of the new
    // one; the API applies a single atomic mutate's ops in array order and
    // checks per-parent caps against that running state, so creating ahead of
    // destroying transiently exceeds the 3-enabled-RSAs-per-ad-group cap and
    // sinks the whole batch. Destroying first keeps the running count within the
    // cap. Removes reference live resource_names only (no temp-id dependency on
    // a create), so leading with them is order-safe. Sorted child-first so a
    // campaign and one of its ad groups can be destroyed in the same batch.
    let mut deletes: Vec<(&'static str, String, String)> = Vec::new();
    for d in &report.diffs {
        if let Action::Delete { live_id } = &d.action {
            let Some(segment) = remove_segment_for(d.kind) else {
                continue;
            };
            deletes.push((
                d.kind,
                format!("customers/{customer_id}/{segment}/{live_id}"),
                d.address.clone(),
            ));
        }
    }
    deletes.sort_by_key(|(kind, _, _)| removal_order_index(kind));
    for (kind, rn, address) in deletes {
        if let Some(env) = remove_envelope_for(kind) {
            mutate_ops.push(json!({ env: { "remove": rn } }));
            operations.push(PlanOperation { address, kind });
        }
    }

    // Switching off an asset link Google attached. `source` is output-only, so
    // the only writable thing about such a link is its status — which is enough,
    // because a paused link does not serve.
    for d in &report.diffs {
        let Action::Pause { live_id } = &d.action else {
            continue;
        };
        let (Some(segment), Some(env)) = (remove_segment_for(d.kind), remove_envelope_for(d.kind))
        else {
            continue;
        };
        mutate_ops.push(json!({
            env: {
                "update": {
                    "resourceName": format!("customers/{customer_id}/{segment}/{live_id}"),
                    "status": "PAUSED",
                },
                "updateMask": "status",
            }
        }));
        operations.push(PlanOperation { address: d.address.clone(), kind: d.kind });
    }

    for b in &input.campaign_budgets {
        let Some(rn) = plan_rn(&refs, &b.id, "campaign_budget", &mut errors) else {
            continue;
        };
        if create_set.contains(&b.id) {
            mutate_ops.push(json!({
                "campaignBudgetOperation": { "create": budget_create(b, rn) }
            }));
            operations.push(PlanOperation { address: b.id.clone(), kind: "campaign_budget" });
        } else if let Some(fields) = update_set.get(&b.id) {
            mutate_ops.push(json!({
                "campaignBudgetOperation": {
                    "update": budget_update_body(b, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: b.id.clone(), kind: "campaign_budget" });
        }
    }
    for c in &input.campaigns {
        let Some(rn) = plan_rn(&refs, &c.id, "campaign", &mut errors) else {
            continue;
        };
        if create_set.contains(&c.id) {
            let budget_rn = match resolve(&refs, &c.campaign_budget, &c.id, "campaign_budget", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            mutate_ops.push(json!({
                "campaignOperation": { "create": campaign_create(c, rn, &budget_rn) }
            }));
            operations.push(PlanOperation { address: c.id.clone(), kind: "campaign" });
        } else if let Some(fields) = update_set.get(&c.id) {
            mutate_ops.push(json!({
                "campaignOperation": {
                    "update": campaign_update_body(c, rn, fields),
                    "updateMask": campaign_update_mask(fields),
                }
            }));
            operations.push(PlanOperation { address: c.id.clone(), kind: "campaign" });
        }
    }
    for g in &input.ad_groups {
        let Some(rn) = plan_rn(&refs, &g.id, "ad_group", &mut errors) else {
            continue;
        };
        if create_set.contains(&g.id) {
            let campaign_rn = match resolve(&refs, &g.campaign, &g.id, "campaign", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            mutate_ops.push(json!({
                "adGroupOperation": { "create": ad_group_create(g, rn, &campaign_rn) }
            }));
            operations.push(PlanOperation { address: g.id.clone(), kind: "ad_group" });
        } else if let Some(fields) = update_set.get(&g.id) {
            mutate_ops.push(json!({
                "adGroupOperation": {
                    "update": ad_group_update_body(g, rn, fields),
                    "updateMask": ad_group_update_mask(g, fields),
                }
            }));
            operations.push(PlanOperation { address: g.id.clone(), kind: "ad_group" });
        }
    }
    // Ahead of the criteria that target them. Unlike a custom audience,
    // `AudienceOperation` *is* a member of `MutateOperation`, so a grouped
    // audience and the criterion attaching it commit in one transaction and the
    // reference resolves through a temp id (issue #169).
    for a in &input.audiences {
        if pending.contains(&a.id) {
            deferred.push(a.id.clone());
            continue;
        }
        let Some(rn) = plan_rn(&refs, &a.id, "audience", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let body = match audience_body(a, &refs, &mut errors) {
                Some(b) => b,
                None => continue,
            };
            mutate_ops.push(json!({
                "audienceOperation": { "create": with_resource_name(body, rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "audience" });
        } else if let Some(fields) = update_set.get(&a.id) {
            let body = match audience_body(a, &refs, &mut errors) {
                Some(b) => b,
                None => continue,
            };
            mutate_ops.push(json!({
                "audienceOperation": {
                    "update": with_resource_name(body, rn),
                    "updateMask": audience_update_mask(fields).join(","),
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "audience" });
        }
    }
    // Ahead of the ads that reference them: the API resolves a temp resource
    // name only against an operation earlier in the same list.
    for a in &input.youtube_video_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "youtube_video_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            mutate_ops.push(json!({
                "assetOperation": { "create": youtube_video_asset_create(a, rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "youtube_video_asset" });
        }
    }
    for a in &input.call_to_action_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "call_to_action_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            mutate_ops.push(json!({
                "assetOperation": { "create": call_to_action_asset_create(a, rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "call_to_action_asset" });
        }
    }
    for a in &input.ad_group_ads {
        let Some(rn) = plan_rn(&refs, &a.id, "ad_group_ad", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let ag_rn = match resolve(&refs, &a.ad_group, &a.id, "ad_group", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            let assets = match resolve_ad_assets(&refs, a, &mut errors) {
                Some(v) => v,
                None => continue,
            };
            mutate_ops.push(json!({
                "adGroupAdOperation": { "create": ad_group_ad_create(a, rn, &ag_rn, &assets) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "ad_group_ad" });
        } else if let Some(fields) = update_set.get(&a.id) {
            // `AdGroupAd.ad` is immutable: the ad itself is edited through
            // `AdService`, whose operation rides in the same batch.
            let (ad_fields, ad_group_ad_fields): (Vec<String>, Vec<String>) =
                fields.iter().cloned().partition(|f| f.starts_with("ad."));
            if !ad_group_ad_fields.is_empty() {
                mutate_ops.push(json!({
                    "adGroupAdOperation": {
                        "update": ad_group_ad_update_body(a, rn, &ad_group_ad_fields),
                        "updateMask": ad_group_ad_fields.join(","),
                    }
                }));
                operations.push(PlanOperation { address: a.id.clone(), kind: "ad_group_ad" });
            }
            if !ad_fields.is_empty() {
                let Some(ad_rn) = ad_rn(customer_id, rn, &a.id, &mut errors) else {
                    continue;
                };
                mutate_ops.push(json!({
                    "adOperation": {
                        "update": ad_update_body(&a.ad, &ad_rn, &ad_fields),
                        "updateMask": ad_update_mask(&ad_fields),
                    }
                }));
                operations.push(PlanOperation { address: a.id.clone(), kind: "ad_group_ad" });
            }
        }
    }
    for cr in &input.ad_group_criteria {
        let Some(rn) = plan_rn(&refs, &cr.id, "ad_group_criterion", &mut errors) else {
            continue;
        };
        if create_set.contains(&cr.id) {
            let ag_rn = match resolve(&refs, &cr.ad_group, &cr.id, "ad_group", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            let audience_rn =
                match criterion_audience_rn(&cr.target, &refs, &pending, &cr.id, &mut errors) {
                    AudienceRef::Ready(rn) => rn,
                    AudienceRef::Pending => {
                        deferred.push(cr.id.clone());
                        continue;
                    }
                    AudienceRef::Unresolvable => continue,
                };
            mutate_ops.push(json!({
                "adGroupCriterionOperation": {
                    "create": ad_group_criterion_create(cr, &ag_rn, audience_rn)
                }
            }));
            operations.push(PlanOperation { address: cr.id.clone(), kind: "ad_group_criterion" });
        } else if let Some(fields) = update_set.get(&cr.id) {
            mutate_ops.push(json!({
                "adGroupCriterionOperation": {
                    "update": ad_group_criterion_update_body(cr, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: cr.id.clone(), kind: "ad_group_criterion" });
        }
    }
    for cr in &input.campaign_criteria {
        let Some(rn) = plan_rn(&refs, &cr.id, "campaign_criterion", &mut errors) else {
            continue;
        };
        if create_set.contains(&cr.id) {
            let camp_rn = match resolve(&refs, &cr.campaign, &cr.id, "campaign", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            let audience_rn =
                match criterion_audience_rn(&cr.target, &refs, &pending, &cr.id, &mut errors) {
                    AudienceRef::Ready(rn) => rn,
                    AudienceRef::Pending => {
                        deferred.push(cr.id.clone());
                        continue;
                    }
                    AudienceRef::Unresolvable => continue,
                };
            mutate_ops.push(json!({
                "campaignCriterionOperation": {
                    "create": campaign_criterion_create(cr, &camp_rn, audience_rn)
                }
            }));
            operations.push(PlanOperation { address: cr.id.clone(), kind: "campaign_criterion" });
        } else if let Some(fields) = update_set.get(&cr.id) {
            mutate_ops.push(json!({
                "campaignCriterionOperation": {
                    "update": campaign_criterion_update_body(cr, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: cr.id.clone(), kind: "campaign_criterion" });
        }
    }
    for c in &input.conversion_actions {
        let Some(rn) = plan_rn(&refs, &c.id, "conversion_action", &mut errors) else {
            continue;
        };
        if create_set.contains(&c.id) {
            mutate_ops.push(json!({
                "conversionActionOperation": { "create": conversion_action_create(c, rn) }
            }));
            operations
                .push(PlanOperation { address: c.id.clone(), kind: "conversion_action" });
        } else if let Some(fields) = update_set.get(&c.id) {
            mutate_ops.push(json!({
                "conversionActionOperation": {
                    "update": conversion_action_update_body(c, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations
                .push(PlanOperation { address: c.id.clone(), kind: "conversion_action" });
        }
    }
    for a in &input.call_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "call_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let action_rn = match a.call_conversion_action.as_ref() {
                Some(addr) if addr.starts_with("customers/") => Some(addr.clone()),
                Some(addr) => match resolve(&refs, addr, &a.id, "call_conversion_action", &mut errors) {
                    Some(s) => Some(s),
                    None => continue,
                },
                None => None,
            };
            mutate_ops.push(json!({
                "assetOperation": { "create": call_asset_create(a, rn, action_rn.as_deref()) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "call_asset" });
        }
    }
    for a in &input.sitelink_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "sitelink_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            mutate_ops.push(json!({
                "assetOperation": { "create": sitelink_asset_create(a, rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "sitelink_asset" });
        }
    }
    for a in &input.callout_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "callout_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            mutate_ops.push(json!({
                "assetOperation": { "create": callout_asset_create(a, rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "callout_asset" });
        }
    }
    for a in &input.structured_snippet_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "structured_snippet_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            mutate_ops.push(json!({
                "assetOperation": { "create": structured_snippet_asset_create(a, rn) }
            }));
            operations.push(PlanOperation {
                address: a.id.clone(),
                kind: "structured_snippet_asset",
            });
        }
    }
    for a in &input.customer_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "customer_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let asset_rn = match resolve(&refs, &a.asset, &a.id, "asset", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            mutate_ops.push(json!({
                "customerAssetOperation": { "create": customer_asset_create(a, &asset_rn) }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "customer_asset" });
        } else if let Some(fields) = update_set.get(&a.id) {
            mutate_ops.push(json!({
                "customerAssetOperation": {
                    "update": customer_asset_update_body(a, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "customer_asset" });
        }
    }
    for a in &input.campaign_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "campaign_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let campaign_rn = match resolve_ref_or_literal(&refs, &a.campaign, &a.id, "campaign", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            let asset_rn = match resolve(&refs, &a.asset, &a.id, "asset", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            mutate_ops.push(json!({
                "campaignAssetOperation": {
                    "create": campaign_asset_create(a, &campaign_rn, &asset_rn)
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "campaign_asset" });
        } else if let Some(fields) = update_set.get(&a.id) {
            mutate_ops.push(json!({
                "campaignAssetOperation": {
                    "update": campaign_asset_update_body(a, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "campaign_asset" });
        }
    }
    for a in &input.ad_group_assets {
        let Some(rn) = plan_rn(&refs, &a.id, "ad_group_asset", &mut errors) else {
            continue;
        };
        if create_set.contains(&a.id) {
            let ad_group_rn = match resolve_ref_or_literal(&refs, &a.ad_group, &a.id, "ad_group", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            let asset_rn = match resolve(&refs, &a.asset, &a.id, "asset", &mut errors) {
                Some(s) => s,
                None => continue,
            };
            mutate_ops.push(json!({
                "adGroupAssetOperation": {
                    "create": ad_group_asset_create(a, &ad_group_rn, &asset_rn)
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "ad_group_asset" });
        } else if let Some(fields) = update_set.get(&a.id) {
            mutate_ops.push(json!({
                "adGroupAssetOperation": {
                    "update": ad_group_asset_update_body(a, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: a.id.clone(), kind: "ad_group_asset" });
        }
    }

    for s in &input.shared_sets {
        let Some(rn) = plan_rn(&refs, &s.id, "shared_set", &mut errors) else {
            continue;
        };
        if create_set.contains(&s.id) {
            mutate_ops.push(json!({
                "sharedSetOperation": { "create": shared_set_create(s, rn) }
            }));
            operations.push(PlanOperation { address: s.id.clone(), kind: "shared_set" });
        } else if let Some(fields) = update_set.get(&s.id) {
            mutate_ops.push(json!({
                "sharedSetOperation": {
                    "update": shared_set_update_body(s, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation { address: s.id.clone(), kind: "shared_set" });
        }
    }

    for c in &input.shared_criteria {
        if !create_set.contains(&c.id) {
            continue;
        }
        let set_rn = if c.shared_set.starts_with("customers/") {
            c.shared_set.clone()
        } else {
            match resolve(&refs, &c.shared_set, &c.id, "shared_set", &mut errors) {
                Some(s) => s,
                None => continue,
            }
        };
        mutate_ops.push(json!({
            "sharedCriterionOperation": {
                "create": shared_criterion_create(&set_rn, &c.keyword)
            }
        }));
        operations.push(PlanOperation {
            address: c.id.clone(),
            kind: "shared_criterion",
        });
    }

    for cs in &input.campaign_shared_sets {
        let Some(rn) = plan_rn(&refs, &cs.id, "campaign_shared_set", &mut errors) else {
            continue;
        };
        if create_set.contains(&cs.id) {
            let camp_rn = if cs.campaign.starts_with("customers/") {
                cs.campaign.clone()
            } else {
                match resolve(&refs, &cs.campaign, &cs.id, "campaign", &mut errors) {
                    Some(s) => s,
                    None => continue,
                }
            };
            let set_rn = if cs.shared_set.starts_with("customers/") {
                cs.shared_set.clone()
            } else {
                match resolve(&refs, &cs.shared_set, &cs.id, "shared_set", &mut errors) {
                    Some(s) => s,
                    None => continue,
                }
            };
            mutate_ops.push(json!({
                "campaignSharedSetOperation": {
                    "create": campaign_shared_set_create(cs, &camp_rn, &set_rn)
                }
            }));
            operations.push(PlanOperation {
                address: cs.id.clone(),
                kind: "campaign_shared_set",
            });
        } else if let Some(fields) = update_set.get(&cs.id) {
            mutate_ops.push(json!({
                "campaignSharedSetOperation": {
                    "update": campaign_shared_set_update_body(cs, rn, fields),
                    "updateMask": fields.join(","),
                }
            }));
            operations.push(PlanOperation {
                address: cs.id.clone(),
                kind: "campaign_shared_set",
            });
        }
    }

    // Label writes: ensure each created / adopted / relabeled resource carries
    // its bidsmith:address label. A brand-new label gets a temp id; an existing
    // one is reused by resource_name (a duplicate label name is an API error).
    // Emitted after the resource creates so the association can reference the
    // resource's own (temp or live) resource_name. A stale association from a
    // prior address is removed. New labels continue the shared `next` temp-id
    // counter: temp ids are unique per request across *all* resource types, so a
    // label restarting at -1 would collide with the first created resource.
    for plan in &report.label_plans {
        let Some(resource_rn) = refs.get(&plan.address).cloned() else {
            errors.push(PlanBuildError {
                address: plan.address.clone(),
                message: "internal error: no resource name for label target".to_string(),
            });
            continue;
        };
        let label_rn = match &plan.existing_label_rn {
            Some(rn) => rn.clone(),
            None => {
                let rn = format!("customers/{customer_id}/labels/{next}");
                next -= 1;
                mutate_ops.push(json!({
                    "labelOperation": {
                        "create": {
                            "resourceName": rn,
                            "name": format!(
                                "{}{}",
                                crate::commands::export::ADDRESS_LABEL_PREFIX,
                                plan.label_address
                            ),
                        }
                    }
                }));
                operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });
                rn
            }
        };
        let (assoc_env, entity_field) = label_assoc_op(plan.kind);
        let mut assoc = Map::new();
        assoc.insert(entity_field.into(), Value::String(resource_rn));
        assoc.insert("label".into(), Value::String(label_rn));
        mutate_ops.push(json!({ assoc_env: { "create": Value::Object(assoc) } }));
        operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });

        if let Some(stale) = &plan.stale_assoc_rn {
            mutate_ops.push(json!({ assoc_env: { "remove": stale } }));
            operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });
        }
    }

    // Claim writes: `bidsmith:owns=<category>` associations recording which
    // criterion categories bidsmith manages on each campaign / ad group.
    // Several parents can claim the same category in one batch, so a
    // freshly-created claim label is minted once and its temp resource_name
    // shared. Releases (stale_assoc_rn) reference live resource_names only.
    let mut claim_label_rns: HashMap<&str, String> = HashMap::new();
    for plan in &report.claim_plans {
        if let Some(stale) = &plan.stale_assoc_rn {
            let (assoc_env, _) = label_assoc_op(plan.kind);
            mutate_ops.push(json!({ assoc_env: { "remove": stale } }));
            operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });
            continue;
        }
        let Some(parent_rn) = refs.get(&plan.address).cloned() else {
            errors.push(PlanBuildError {
                address: plan.address.clone(),
                message: "internal error: no resource name for claim target".to_string(),
            });
            continue;
        };
        let label_rn = match plan
            .existing_label_rn
            .clone()
            .or_else(|| claim_label_rns.get(plan.category).cloned())
        {
            Some(rn) => rn,
            None => {
                let rn = format!("customers/{customer_id}/labels/{next}");
                next -= 1;
                mutate_ops.push(json!({
                    "labelOperation": {
                        "create": {
                            "resourceName": rn,
                            "name": format!(
                                "{}{}",
                                crate::commands::export::OWNS_LABEL_PREFIX,
                                plan.category
                            ),
                        }
                    }
                }));
                operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });
                claim_label_rns.insert(plan.category, rn.clone());
                rn
            }
        };
        let (assoc_env, entity_field) = label_assoc_op(plan.kind);
        let mut assoc = Map::new();
        assoc.insert(entity_field.into(), Value::String(parent_rn));
        assoc.insert("label".into(), Value::String(label_rn));
        mutate_ops.push(json!({ assoc_env: { "create": Value::Object(assoc) } }));
        operations.push(PlanOperation { address: plan.address.clone(), kind: "label" });
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let body = json!({
        "mutateOperations": mutate_ops,
        "validateOnly": validate_only,
    });
    Ok(PlanBody { body, operations, deferred })
}

fn remove_segment_for(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "campaign_budget" => "campaignBudgets",
        "campaign" => "campaigns",
        "ad_group" => "adGroups",
        "ad_group_ad" => "adGroupAds",
        "ad_group_criterion" => "adGroupCriteria",
        "campaign_criterion" => "campaignCriteria",
        "shared_criterion" => "sharedCriteria",
        "customer_asset" => "customerAssets",
        "campaign_asset" => "campaignAssets",
        "ad_group_asset" => "adGroupAssets",
        _ => return None,
    })
}

/// Build a REMOVE-only googleAds:mutate body for the given (kind, resource_name)
/// pairs. Sorts into the API's required removal order (children before parents)
/// before emitting operations. Unknown kinds are skipped.
pub fn build_remove_only_mutate(operations: &[(&str, String)], validate_only: bool) -> Value {
    let mut ordered: Vec<&(&str, String)> = operations.iter().collect();
    ordered.sort_by_key(|(kind, _)| removal_order_index(kind));
    let mutate_ops: Vec<Value> = ordered
        .iter()
        .filter_map(|(kind, rn)| {
            remove_envelope_for(kind).map(|env| json!({ env: { "remove": rn } }))
        })
        .collect();
    json!({
        "mutateOperations": mutate_ops,
        "validateOnly": validate_only,
    })
}

/// The mutate envelope and entity-reference field for a label association of a
/// given labelable kind.
fn label_assoc_op(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "ad_group" => ("adGroupLabelOperation", "adGroup"),
        "ad_group_ad" => ("adGroupAdLabelOperation", "adGroupAd"),
        _ => ("campaignLabelOperation", "campaign"),
    }
}

fn remove_envelope_for(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "campaign_budget" => "campaignBudgetOperation",
        "campaign" => "campaignOperation",
        "ad_group" => "adGroupOperation",
        "ad_group_ad" => "adGroupAdOperation",
        "ad_group_criterion" => "adGroupCriterionOperation",
        "campaign_criterion" => "campaignCriterionOperation",
        "shared_criterion" => "sharedCriterionOperation",
        "customer_asset" => "customerAssetOperation",
        "campaign_asset" => "campaignAssetOperation",
        "ad_group_asset" => "adGroupAssetOperation",
        _ => return None,
    })
}

fn removal_order_index(kind: &str) -> usize {
    match kind {
        "ad_group_asset" => 0,
        "campaign_asset" => 1,
        "customer_asset" => 2,
        "ad_group_criterion" => 3,
        "campaign_criterion" => 4,
        "ad_group_ad" => 5,
        "ad_group" => 6,
        "campaign" => 7,
        "campaign_budget" => 8,
        _ => usize::MAX,
    }
}

fn to_micro_degrees(decimal_degrees: f64) -> i64 {
    (decimal_degrees * 1_000_000.0).round() as i64
}

fn temp_rn(customer_id: &str, segment: &str, idx: i32) -> String {
    format!("customers/{customer_id}/{segment}/{idx}")
}

fn composite_rn(
    customer_id: &str,
    segment: &str,
    refs: &HashMap<String, String>,
    parent_address: &str,
    idx: i32,
) -> String {
    let parent_id = refs
        .get(parent_address)
        .and_then(|rn| rn.rsplit('/').next())
        .unwrap_or("0");
    format!("customers/{customer_id}/{segment}/{parent_id}~{idx}")
}

fn budget_update_body(b: &JsonBudget, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        match f.as_str() {
            "name" => {
                m.insert("name".into(), Value::String(b.name.clone()));
            }
            "amount_micros" => {
                m.insert("amountMicros".into(), micros(b.amount_micros));
            }
            "total_amount_micros" => {
                m.insert("totalAmountMicros".into(), micros(b.total_amount_micros));
            }
            "delivery_method" => {
                m.insert(
                    "deliveryMethod".into(),
                    b.delivery_method
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
            "explicitly_shared" => {
                m.insert(
                    "explicitlyShared".into(),
                    b.explicitly_shared.map(Value::Bool).unwrap_or(Value::Null),
                );
            }
            _ => {}
        }
    }
    Value::Object(m)
}

/// A changed field is its own mask path, except a bidding-strategy switch —
/// which the API only accepts spelled out as the strategy's subfields, see
/// [`crate::schema::CAMPAIGN_BIDDING_MASK_PATHS`].
fn campaign_update_mask(fields: &[String]) -> String {
    let mut paths: Vec<&str> = Vec::new();
    for f in fields {
        match crate::schema::campaign_bidding_mask_paths(f) {
            Some(strategy) => paths.extend_from_slice(strategy),
            None => paths.push(tracking_mask_path(f)),
        }
    }
    paths.join(",")
}

/// Where bidsmith's spelling differs from the API field — and therefore the
/// update mask path: `custom_parameters` is `url_custom_parameters`, and the
/// `.bid` flight dates are the API's date-time fields.
fn tracking_mask_path(field: &str) -> &str {
    match field {
        "custom_parameters" => "url_custom_parameters",
        "ad.custom_parameters" => "ad.url_custom_parameters",
        "start_date" => "start_date_time",
        "end_date" => "end_date_time",
        other => other,
    }
}

/// The `.bid` model is daily; the API wants "yyyy-MM-dd HH:mm:ss", with the
/// time component pinned to the edges of the day for daily granularity.
fn start_date_time(date: &str) -> String {
    format!("{date} 00:00:00")
}

fn end_date_time(date: &str) -> String {
    format!("{date} 23:59:59")
}

/// Both tracking fields at once, for a create body — only what the file
/// actually declared, since an omitted one is unmanaged rather than empty.
fn put_tracking_all(
    m: &mut Map<String, Value>,
    suffix: &Option<String>,
    params: &Option<Vec<JsonCustomParameter>>,
) {
    if suffix.is_some() {
        put_tracking(m, "final_url_suffix", suffix, params);
    }
    if params.is_some() {
        put_tracking(m, "custom_parameters", suffix, params);
    }
}

/// `tracking_mask_path` per field plus the channel-controls expansion, which
/// needs the ad group to know which `oneof` arm the paths must reach.
fn ad_group_update_mask(g: &JsonAdGroup, fields: &[String]) -> String {
    fields
        .iter()
        .flat_map(|f| match f.as_str() {
            "demand_gen_ad_group_settings.channel_controls" => g
                .demand_gen_ad_group_settings
                .as_ref()
                .and_then(|s| s.channel_controls.as_ref())
                .map(channel_controls_mask_paths)
                .unwrap_or_default(),
            other => vec![tracking_mask_path(other).to_string()],
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Write the tracking pair into an update/create body under `m`.
fn put_tracking(
    m: &mut Map<String, Value>,
    field: &str,
    suffix: &Option<String>,
    params: &Option<Vec<JsonCustomParameter>>,
) -> bool {
    match field {
        "final_url_suffix" => {
            if let Some(s) = suffix {
                m.insert("finalUrlSuffix".into(), Value::String(s.clone()));
            }
            true
        }
        "custom_parameters" => {
            let list = params.as_deref().unwrap_or(&[]);
            m.insert(
                "urlCustomParameters".into(),
                Value::Array(
                    list.iter()
                        .map(|p| json!({ "key": p.key, "value": p.value }))
                        .collect(),
                ),
            );
            true
        }
        _ => false,
    }
}

fn campaign_update_body(c: &JsonCampaign, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        put_tracking(&mut m, f, &c.final_url_suffix, &c.custom_parameters);
    }
    let mut manual_cpc_sub: Option<Map<String, Value>> = None;
    let mut network_sub: Option<Map<String, Value>> = None;
    let mut geo_sub: Option<Map<String, Value>> = None;
    let mut inventory_sub: Option<Map<String, Value>> = None;
    for f in fields {
        match f.as_str() {
            "name" => {
                m.insert("name".into(), Value::String(c.name.clone()));
            }
            "status" => {
                if let Some(s) = &c.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            "contains_eu_political_advertising" => {
                if let Some(s) = &c.contains_eu_political_advertising {
                    m.insert(
                        "containsEuPoliticalAdvertising".into(),
                        Value::String(s.clone()),
                    );
                }
            }
            "start_date" => {
                if let Some(s) = &c.start_date {
                    m.insert("startDateTime".into(), Value::String(start_date_time(s)));
                }
            }
            "end_date" => {
                if let Some(s) = &c.end_date {
                    m.insert("endDateTime".into(), Value::String(end_date_time(s)));
                }
            }
            "manual_cpc.enhanced_cpc_enabled" => {
                let sub = manual_cpc_sub.get_or_insert_with(Map::new);
                if let Some(e) = c.manual_cpc.as_ref().and_then(|m| m.enhanced_cpc_enabled) {
                    sub.insert("enhancedCpcEnabled".into(), Value::Bool(e));
                }
            }
            // Switching which member of the bidding `oneof` is set.
            "manual_cpc" | "manual_cpm" | "manual_cpv" | "target_cpm" | "target_cpv"
            | "target_impression_share" | "target_spend" => {
                if let Some((field, body)) = bidding_strategy_value(c) {
                    m.insert(field.into(), body);
                }
            }
            // A subfield change within the declared strategy sends the whole
            // declared message; the mask limits what the API applies, and a
            // masked field the body omits is how a clear goes out.
            f2 if f2.starts_with("target_impression_share.")
                || f2.starts_with("target_spend.") =>
            {
                if let Some((field, body)) = bidding_strategy_value(c) {
                    m.insert(field.into(), body);
                }
            }
            // A repeated field is replaced wholesale; an empty list clears it.
            "frequency_caps" => {
                m.insert("frequencyCaps".into(), frequency_caps_value(c));
            }
            "asset_automation_settings" => {
                m.insert(
                    "assetAutomationSettings".into(),
                    asset_automation_value(c),
                );
            }
            f2 if f2.starts_with("dynamic_search_ads_setting.") => {
                // Google requires the domain and its language together, so a
                // change to either sends the whole message; the mask still
                // limits what it applies.
                if let Some(v) = dynamic_search_ads_value(c) {
                    m.insert("dynamicSearchAdsSetting".into(), v);
                }
            }
            "ai_max_setting.enable_ai_max" => {
                if let Some(v) = c.ai_max_setting.as_ref().and_then(|a| a.enable_ai_max) {
                    m.insert("aiMaxSetting".into(), json!({ "enableAiMax": v }));
                }
            }
            "targeting_setting.target_restrictions" => {
                m.insert(
                    "targetingSetting".into(),
                    targeting_setting_value(c.targeting_setting.as_ref()),
                );
            }
            other => {
                if let Some((field, json)) = other
                    .strip_prefix("network_settings.")
                    .and_then(|f| {
                        crate::schema::NETWORK_SETTINGS_FIELDS
                            .iter()
                            .find(|(field, _)| *field == f)
                    })
                {
                    let sub = network_sub.get_or_insert_with(Map::new);
                    if let Some(v) = c.network_settings.as_ref().and_then(|n| n.get(field)) {
                        sub.insert((*json).into(), Value::Bool(v));
                    }
                }
                if let Some((field, json)) = other
                    .strip_prefix("geo_target_type_setting.")
                    .and_then(|f| {
                        crate::schema::GEO_TARGET_TYPE_FIELDS
                            .iter()
                            .find(|(field, _)| *field == f)
                    })
                {
                    let sub = geo_sub.get_or_insert_with(Map::new);
                    if let Some(v) = c.geo_target_type_setting.as_ref().and_then(|g| g.get(field)) {
                        sub.insert((*json).into(), Value::String(v.to_string()));
                    }
                }
                if let Some((field, json)) = other
                    .strip_prefix("video_campaign_settings.video_ad_inventory_control.")
                    .and_then(|f| {
                        crate::schema::VIDEO_AD_INVENTORY_FIELDS
                            .iter()
                            .find(|(field, _)| *field == f)
                    })
                {
                    let sub = inventory_sub.get_or_insert_with(Map::new);
                    if let Some(v) = c.video_ad_inventory(field) {
                        sub.insert((*json).into(), Value::Bool(v));
                    }
                }
            }
        }
    }
    if let Some(sub) = manual_cpc_sub {
        m.insert("manualCpc".into(), Value::Object(sub));
    }
    if let Some(sub) = network_sub {
        m.insert("networkSettings".into(), Value::Object(sub));
    }
    if let Some(sub) = geo_sub {
        m.insert("geoTargetTypeSetting".into(), Value::Object(sub));
    }
    if let Some(sub) = inventory_sub {
        m.insert(
            "videoCampaignSettings".into(),
            json!({ "videoAdInventoryControl": Value::Object(sub) }),
        );
    }
    Value::Object(m)
}

fn ad_group_update_body(g: &JsonAdGroup, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        if put_tracking(&mut m, f, &g.final_url_suffix, &g.custom_parameters) {
            continue;
        }
        match f.as_str() {
            "name" => {
                m.insert("name".into(), Value::String(g.name.clone()));
            }
            "status" => {
                if let Some(s) = &g.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            "type" => {
                if let Some(t) = &g.ty {
                    m.insert("type".into(), Value::String(t.clone()));
                }
            }
            "targeting_setting.target_restrictions" => {
                m.insert(
                    "targetingSetting".into(),
                    targeting_setting_value(g.targeting_setting.as_ref()),
                );
            }
            "ai_max_ad_group_setting.disable_search_term_matching" => {
                if let Some(v) = g
                    .ai_max_ad_group_setting
                    .as_ref()
                    .and_then(|a| a.disable_search_term_matching)
                {
                    m.insert(
                        "aiMaxAdGroupSetting".into(),
                        json!({ "disableSearchTermMatching": v }),
                    );
                }
            }
            "demand_gen_ad_group_settings.channel_controls" => {
                if let Some(v) = g
                    .demand_gen_ad_group_settings
                    .as_ref()
                    .and_then(|s| s.channel_controls.as_ref())
                    .and_then(channel_controls_value)
                {
                    m.insert(
                        "demandGenAdGroupSettings".into(),
                        json!({ "channelControls": v }),
                    );
                }
            }
            other => {
                if let Some((field, json)) = crate::schema::AD_GROUP_BID_FIELDS
                    .iter()
                    .find(|(field, _)| *field == other)
                {
                    if let Some(c) = g.bid(field) {
                        m.insert((*json).into(), Value::String(c.to_string()));
                    }
                }
            }
        }
    }
    Value::Object(m)
}

fn ad_group_ad_update_body(a: &JsonAdGroupAd, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    if fields.iter().any(|f| f == "status") {
        if let Some(s) = &a.status {
            m.insert("status".into(), Value::String(s.clone()));
        }
    }
    Value::Object(m)
}

/// `customers/{cid}/ads/{ad_id}` — the `AdService` name of the ad behind an
/// `adGroupAds/{ad_group_id}~{ad_id}` resource name.
fn ad_rn(
    customer_id: &str,
    ad_group_ad_rn: &str,
    address: &str,
    errors: &mut Vec<PlanBuildError>,
) -> Option<String> {
    match ad_group_ad_rn.rsplit_once('~') {
        Some((_, ad_id)) => Some(format!("customers/{customer_id}/ads/{ad_id}")),
        None => {
            errors.push(PlanBuildError {
                address: address.to_string(),
                message: format!(
                    "internal error: live ad_group_ad resource name '{ad_group_ad_rn}' carries \
                     no ad id"
                ),
            });
            None
        }
    }
}

/// The `Ad` an `AdOperation.update` carries: only the fields in the mask, with
/// a cleared optional written as `null` so the mask can clear it live.
fn ad_update_body(ad: &JsonAd, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut rsa_sub: Map<String, Value> = Map::new();
    let rsa = ad.responsive_search_ad.as_ref();
    for f in fields {
        let Some(field) = f.strip_prefix("ad.") else {
            continue;
        };
        match field {
            "final_urls" => {
                m.insert("finalUrls".into(), string_list(&ad.final_urls));
            }
            "final_mobile_urls" => {
                m.insert("finalMobileUrls".into(), string_list(&ad.final_mobile_urls));
            }
            "responsive_search_ad.headlines" => {
                if let Some(rsa) = rsa {
                    rsa_sub.insert(
                        "headlines".into(),
                        Value::Array(rsa.headlines.iter().map(asset_value).collect()),
                    );
                }
            }
            "responsive_search_ad.descriptions" => {
                if let Some(rsa) = rsa {
                    rsa_sub.insert(
                        "descriptions".into(),
                        Value::Array(rsa.descriptions.iter().map(asset_value).collect()),
                    );
                }
            }
            "responsive_search_ad.path1" => {
                rsa_sub.insert("path1".into(), optional_string(rsa.and_then(|r| r.path1.as_deref())));
            }
            "responsive_search_ad.path2" => {
                rsa_sub.insert("path2".into(), optional_string(rsa.and_then(|r| r.path2.as_deref())));
            }
            other => {
                put_tracking(&mut m, other, &ad.final_url_suffix, &ad.custom_parameters);
            }
        }
    }
    if !rsa_sub.is_empty() {
        m.insert("responsiveSearchAd".into(), Value::Object(rsa_sub));
    }
    Value::Object(m)
}

/// `ad.`-prefixed diff fields as `Ad` mask paths.
fn ad_update_mask(fields: &[String]) -> String {
    fields
        .iter()
        .map(|f| tracking_mask_path(f.strip_prefix("ad.").unwrap_or(f)))
        .collect::<Vec<_>>()
        .join(",")
}

fn string_list(values: &[String]) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

fn optional_string(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| Value::String(v.to_string()))
}

fn ad_group_criterion_update_body(
    cr: &JsonAdGroupCriterion,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        match f.as_str() {
            "status" => {
                if let Some(s) = &cr.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            "negative" => {
                if let Some(n) = cr.negative {
                    m.insert("negative".into(), Value::Bool(n));
                }
            }
            "cpc_bid_micros" => {
                if let Some(c) = cr.cpc_bid_micros {
                    m.insert("cpcBidMicros".into(), Value::String(c.to_string()));
                }
            }
            "bid_modifier" => {
                if let Some(bm) = cr.bid_modifier {
                    if let Some(n) = serde_json::Number::from_f64(bm) {
                        m.insert("bidModifier".into(), Value::Number(n));
                    }
                }
            }
            _ => {}
        }
    }
    Value::Object(m)
}

fn campaign_criterion_update_body(
    cr: &JsonCampaignCriterion,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        match f.as_str() {
            "status" => {
                if let Some(s) = &cr.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            "negative" => {
                if let Some(n) = cr.negative {
                    m.insert("negative".into(), Value::Bool(n));
                }
            }
            "bid_modifier" => {
                if let Some(bm) = cr.bid_modifier {
                    if let Some(n) = serde_json::Number::from_f64(bm) {
                        m.insert("bidModifier".into(), Value::Number(n));
                    }
                }
            }
            _ => {}
        }
    }
    Value::Object(m)
}

fn conversion_action_create(c: &JsonConversionAction, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("name".into(), Value::String(c.name.clone()));
    m.insert("type".into(), Value::String(c.ty.clone()));
    m.insert("category".into(), Value::String(c.category.clone()));
    if let Some(s) = &c.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    if let Some(ct) = &c.counting_type {
        m.insert("countingType".into(), Value::String(ct.clone()));
    }
    if let Some(b) = c.primary_for_goal {
        m.insert("primaryForGoal".into(), Value::Bool(b));
    }
    if let Some(b) = c.include_in_conversions_metric {
        m.insert("includeInConversionsMetric".into(), Value::Bool(b));
    }
    if let Some(d) = c.click_through_lookback_window_days {
        m.insert(
            "clickThroughLookbackWindowDays".into(),
            Value::String(d.to_string()),
        );
    }
    if let Some(d) = c.view_through_lookback_window_days {
        m.insert(
            "viewThroughLookbackWindowDays".into(),
            Value::String(d.to_string()),
        );
    }
    if let Some(d) = c.phone_call_duration_seconds {
        m.insert(
            "phoneCallDurationSeconds".into(),
            Value::String(d.to_string()),
        );
    }
    if let Some(vs) = &c.value_settings {
        m.insert("valueSettings".into(), value_settings_value(vs));
    }
    if let Some(model) = c
        .attribution_model_settings
        .as_ref()
        .and_then(|a| a.attribution_model.as_ref())
    {
        m.insert(
            "attributionModelSettings".into(),
            json!({ "attributionModel": model }),
        );
    }
    Value::Object(m)
}

fn value_settings_value(vs: &crate::commands::export::JsonValueSettings) -> Value {
    let mut sub = Map::new();
    if let Some(v) = vs.default_value {
        if let Some(n) = serde_json::Number::from_f64(v) {
            sub.insert("defaultValue".into(), Value::Number(n));
        }
    }
    if let Some(s) = &vs.default_currency_code {
        sub.insert("defaultCurrencyCode".into(), Value::String(s.clone()));
    }
    if let Some(b) = vs.always_use_default_value {
        sub.insert("alwaysUseDefaultValue".into(), Value::Bool(b));
    }
    Value::Object(sub)
}

fn conversion_action_update_body(
    c: &JsonConversionAction,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut value_settings_sub: Option<Map<String, Value>> = None;
    for f in fields {
        match f.as_str() {
            "status" => {
                if let Some(s) = &c.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            "counting_type" => {
                if let Some(ct) = &c.counting_type {
                    m.insert("countingType".into(), Value::String(ct.clone()));
                }
            }
            "primary_for_goal" => {
                if let Some(b) = c.primary_for_goal {
                    m.insert("primaryForGoal".into(), Value::Bool(b));
                }
            }
            "include_in_conversions_metric" => {
                if let Some(b) = c.include_in_conversions_metric {
                    m.insert("includeInConversionsMetric".into(), Value::Bool(b));
                }
            }
            "phone_call_duration_seconds" => {
                if let Some(d) = c.phone_call_duration_seconds {
                    m.insert(
                        "phoneCallDurationSeconds".into(),
                        Value::String(d.to_string()),
                    );
                }
            }
            "attribution_model_settings.attribution_model" => {
                if let Some(model) = c
                    .attribution_model_settings
                    .as_ref()
                    .and_then(|a| a.attribution_model.as_ref())
                {
                    m.insert(
                        "attributionModelSettings".into(),
                        json!({ "attributionModel": model }),
                    );
                }
            }
            "click_through_lookback_window_days" => {
                if let Some(d) = c.click_through_lookback_window_days {
                    m.insert(
                        "clickThroughLookbackWindowDays".into(),
                        Value::String(d.to_string()),
                    );
                }
            }
            "view_through_lookback_window_days" => {
                if let Some(d) = c.view_through_lookback_window_days {
                    m.insert(
                        "viewThroughLookbackWindowDays".into(),
                        Value::String(d.to_string()),
                    );
                }
            }
            "value_settings.default_value" => {
                let sub = value_settings_sub.get_or_insert_with(Map::new);
                if let Some(v) = c.value_settings.as_ref().and_then(|v| v.default_value) {
                    if let Some(n) = serde_json::Number::from_f64(v) {
                        sub.insert("defaultValue".into(), Value::Number(n));
                    }
                }
            }
            "value_settings.default_currency_code" => {
                let sub = value_settings_sub.get_or_insert_with(Map::new);
                if let Some(s) = c
                    .value_settings
                    .as_ref()
                    .and_then(|v| v.default_currency_code.clone())
                {
                    sub.insert("defaultCurrencyCode".into(), Value::String(s));
                }
            }
            "value_settings.always_use_default_value" => {
                let sub = value_settings_sub.get_or_insert_with(Map::new);
                if let Some(b) = c
                    .value_settings
                    .as_ref()
                    .and_then(|v| v.always_use_default_value)
                {
                    sub.insert("alwaysUseDefaultValue".into(), Value::Bool(b));
                }
            }
            _ => {}
        }
    }
    if let Some(sub) = value_settings_sub {
        m.insert("valueSettings".into(), Value::Object(sub));
    }
    Value::Object(m)
}

fn call_asset_create(a: &JsonCallAsset, resource_name: &str, action_rn: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut call = Map::new();
    call.insert("countryCode".into(), Value::String(a.country_code.clone()));
    call.insert("phoneNumber".into(), Value::String(a.phone_number.clone()));
    if let Some(s) = &a.call_conversion_reporting_state {
        call.insert("callConversionReportingState".into(), Value::String(s.clone()));
    }
    if let Some(action_rn) = action_rn {
        call.insert(
            "callConversionAction".into(),
            Value::String(action_rn.to_string()),
        );
    }
    m.insert("callAsset".into(), Value::Object(call));
    Value::Object(m)
}

// No resourceName, for the same reason as `campaign_asset_create`: the id is
// the composite asset_id~field_type, and a bare temp id is BAD_RESOURCE_ID.
fn customer_asset_create(a: &JsonCustomerAsset, asset_rn: &str) -> Value {
    let mut m = Map::new();
    m.insert("asset".into(), Value::String(asset_rn.to_string()));
    m.insert("fieldType".into(), Value::String(a.field_type.clone()));
    if let Some(s) = &a.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    Value::Object(m)
}

fn customer_asset_update_body(
    a: &JsonCustomerAsset,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        if f == "status" {
            if let Some(s) = &a.status {
                m.insert("status".into(), Value::String(s.clone()));
            }
        }
    }
    Value::Object(m)
}

fn string_array(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

fn sitelink_asset_create(a: &JsonSitelinkAsset, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    if !a.final_urls.is_empty() {
        m.insert("finalUrls".into(), string_array(&a.final_urls));
    }
    let mut s = Map::new();
    s.insert("linkText".into(), Value::String(a.link_text.clone()));
    if let Some(d) = &a.description1 {
        s.insert("description1".into(), Value::String(d.clone()));
    }
    if let Some(d) = &a.description2 {
        s.insert("description2".into(), Value::String(d.clone()));
    }
    m.insert("sitelinkAsset".into(), Value::Object(s));
    Value::Object(m)
}

fn callout_asset_create(a: &JsonCalloutAsset, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut c = Map::new();
    c.insert("calloutText".into(), Value::String(a.text.clone()));
    m.insert("calloutAsset".into(), Value::Object(c));
    Value::Object(m)
}

fn youtube_video_asset_create(a: &JsonYoutubeVideoAsset, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut y = Map::new();
    y.insert(
        "youtubeVideoId".into(),
        Value::String(a.youtube_video_id.clone()),
    );
    if let Some(t) = &a.youtube_video_title {
        y.insert("youtubeVideoTitle".into(), Value::String(t.clone()));
    }
    m.insert("youtubeVideoAsset".into(), Value::Object(y));
    Value::Object(m)
}

fn call_to_action_asset_create(a: &JsonCallToActionAsset, resource_name: &str) -> Value {
    json!({
        "resourceName": resource_name,
        "callToActionAsset": { "callToAction": a.call_to_action },
    })
}

fn structured_snippet_asset_create(a: &JsonStructuredSnippetAsset, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    let mut s = Map::new();
    s.insert("header".into(), Value::String(a.header.clone()));
    s.insert("values".into(), string_array(&a.values));
    m.insert("structuredSnippetAsset".into(), Value::Object(s));
    Value::Object(m)
}

// No resourceName: the campaignAsset id is the composite
// campaign_id~asset_id~field_type, so pinning it would leak a referenced new
// asset's temp negative id into this op's own id. The campaign / asset fields
// carry the references.
fn campaign_asset_create(a: &JsonCampaignAsset, campaign_rn: &str, asset_rn: &str) -> Value {
    let mut m = Map::new();
    m.insert("campaign".into(), Value::String(campaign_rn.to_string()));
    m.insert("asset".into(), Value::String(asset_rn.to_string()));
    m.insert("fieldType".into(), Value::String(a.field_type.clone()));
    if let Some(s) = &a.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    Value::Object(m)
}

fn campaign_asset_update_body(
    a: &JsonCampaignAsset,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        if f == "status" {
            if let Some(s) = &a.status {
                m.insert("status".into(), Value::String(s.clone()));
            }
        }
    }
    Value::Object(m)
}

fn ad_group_asset_create(a: &JsonAdGroupAsset, ad_group_rn: &str, asset_rn: &str) -> Value {
    let mut m = Map::new();
    m.insert("adGroup".into(), Value::String(ad_group_rn.to_string()));
    m.insert("asset".into(), Value::String(asset_rn.to_string()));
    m.insert("fieldType".into(), Value::String(a.field_type.clone()));
    if let Some(s) = &a.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    Value::Object(m)
}

fn ad_group_asset_update_body(
    a: &JsonAdGroupAsset,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        if f == "status" {
            if let Some(s) = &a.status {
                m.insert("status".into(), Value::String(s.clone()));
            }
        }
    }
    Value::Object(m)
}

fn shared_set_create(s: &JsonSharedSet, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("name".into(), Value::String(s.name.clone()));
    let ty = s.ty.clone().unwrap_or_else(|| "NEGATIVE_KEYWORDS".to_string());
    m.insert("type".into(), Value::String(ty));
    if let Some(st) = &s.status {
        m.insert("status".into(), Value::String(st.clone()));
    }
    Value::Object(m)
}

fn shared_set_update_body(s: &JsonSharedSet, resource_name: &str, fields: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        match f.as_str() {
            "status" => {
                if let Some(st) = &s.status {
                    m.insert("status".into(), Value::String(st.clone()));
                }
            }
            "type" => {
                if let Some(t) = &s.ty {
                    m.insert("type".into(), Value::String(t.clone()));
                }
            }
            _ => {}
        }
    }
    Value::Object(m)
}

fn shared_criterion_create(
    shared_set_rn: &str,
    kw: &crate::commands::export::JsonKeyword,
) -> Value {
    // No resourceName: the API rejects creates that pin the server-assigned criterion_id.
    let mut m = Map::new();
    m.insert("sharedSet".into(), Value::String(shared_set_rn.to_string()));
    let mut keyword = Map::new();
    keyword.insert("text".into(), Value::String(kw.text.clone()));
    keyword.insert("matchType".into(), Value::String(kw.match_type.clone()));
    m.insert("keyword".into(), Value::Object(keyword));
    Value::Object(m)
}

fn campaign_shared_set_create(
    cs: &JsonCampaignSharedSet,
    campaign_rn: &str,
    shared_set_rn: &str,
) -> Value {
    // No resourceName: the campaignSharedSet id is the composite
    // campaign_id~shared_set_id, so pinning it would leak a referenced set's
    // temp negative id into this op's own id — and the API reads any negative
    // component as a temp-id *claim*, colliding when N attachments reference
    // one new set. The campaign / sharedSet fields carry the references.
    let mut m = Map::new();
    m.insert("campaign".into(), Value::String(campaign_rn.to_string()));
    m.insert("sharedSet".into(), Value::String(shared_set_rn.to_string()));
    if let Some(st) = &cs.status {
        m.insert("status".into(), Value::String(st.clone()));
    }
    Value::Object(m)
}

fn campaign_shared_set_update_body(
    cs: &JsonCampaignSharedSet,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        if f == "status" {
            if let Some(s) = &cs.status {
                m.insert("status".into(), Value::String(s.clone()));
            }
        }
    }
    Value::Object(m)
}

fn resolve(
    refs: &HashMap<String, String>,
    address: &str,
    owner: &str,
    field: &str,
    errors: &mut Vec<PlanBuildError>,
) -> Option<String> {
    match refs.get(address) {
        Some(rn) => Some(rn.clone()),
        None => {
            errors.push(PlanBuildError {
                address: owner.to_string(),
                message: format!("unresolved reference '{address}' for field '{field}'"),
            });
            None
        }
    }
}

/// What the criterion's `audience` block resolves to on this pass.
enum AudienceRef {
    /// Nothing to resolve, or the resource name is in hand.
    Ready(Option<String>),
    /// A declared custom audience this run has not created yet — retry later.
    Pending,
    /// A reference that names nothing; the error is already recorded.
    Unresolvable,
}

/// A grouped audience rides the same batch as the criterion attaching it, so a
/// create has a temp resource name in `refs` already; only the two kinds that
/// route through their own service, or wait on one, can be pending.
fn criterion_audience_rn(
    cr: &JsonCriterion,
    refs: &HashMap<String, String>,
    pending: &HashSet<String>,
    owner: &str,
    errors: &mut Vec<PlanBuildError>,
) -> AudienceRef {
    match cr.audience.as_ref().and_then(JsonAudience::source) {
        Some((field @ ("custom_audience" | "audience"), v)) => {
            if pending.contains(v) {
                return AudienceRef::Pending;
            }
            match resolve_ref_or_literal(refs, v, owner, field, errors) {
                Some(rn) => AudienceRef::Ready(Some(rn)),
                None => AudienceRef::Unresolvable,
            }
        }
        Some((_, v)) => AudienceRef::Ready(Some(v.to_string())),
        None => AudienceRef::Ready(None),
    }
}

/// Resolve a reference that may be either a typed address (looked up in `refs`)
/// or a literal Google Ads resource-name string (`customers/…`), used passthrough.
fn resolve_ref_or_literal(
    refs: &HashMap<String, String>,
    address: &str,
    owner: &str,
    field: &str,
    errors: &mut Vec<PlanBuildError>,
) -> Option<String> {
    if address.starts_with("customers/") {
        return Some(address.to_string());
    }
    resolve(refs, address, owner, field, errors)
}

/// The trailing id segment of a reference — the literal's own last segment when
/// it's a `customers/…` resource name, otherwise the last segment of its
/// planned resource name (a live id or a temp negative id). `0` if unresolved.
fn id_from_ref(refs: &HashMap<String, String>, address: &str) -> String {
    let rn = if address.starts_with("customers/") {
        address
    } else {
        match refs.get(address) {
            Some(rn) => rn.as_str(),
            None => return "0".to_string(),
        }
    };
    rn.rsplit('/').next().unwrap_or("0").to_string()
}

fn plan_rn<'a>(
    refs: &'a HashMap<String, String>,
    id: &str,
    kind: &'static str,
    errors: &mut Vec<PlanBuildError>,
) -> Option<&'a String> {
    match refs.get(id) {
        Some(rn) => Some(rn),
        None => {
            errors.push(PlanBuildError {
                address: id.to_string(),
                message: format!("internal error: no planned resource name for {kind} '{id}'"),
            });
            None
        }
    }
}

/// Google Ads takes 64-bit amounts as JSON strings. A cleared one is `null`,
/// which only an update mask can carry.
fn micros(value: Option<i64>) -> Value {
    match value {
        Some(v) => Value::String(v.to_string()),
        None => Value::Null,
    }
}

fn budget_create(b: &JsonBudget, resource_name: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("name".into(), Value::String(b.name.clone()));
    // The two amounts are mutually exclusive, and which one applies is decided
    // by `period` — which the API defaults to DAILY, so it only needs saying
    // for the other one.
    if b.is_custom_period() {
        m.insert(
            "period".into(),
            Value::String(crate::schema::CUSTOM_PERIOD.to_string()),
        );
        if let Some(v) = b.total_amount_micros {
            m.insert("totalAmountMicros".into(), Value::String(v.to_string()));
        }
    } else if let Some(v) = b.amount_micros {
        m.insert("amountMicros".into(), Value::String(v.to_string()));
    }
    if let Some(t) = &b.ty {
        m.insert("type".into(), Value::String(t.clone()));
    }
    if let Some(dm) = &b.delivery_method {
        m.insert("deliveryMethod".into(), Value::String(dm.clone()));
    }
    if let Some(es) = b.explicitly_shared {
        m.insert("explicitlyShared".into(), Value::Bool(es));
    }
    Value::Object(m)
}

fn campaign_create(c: &JsonCampaign, resource_name: &str, budget_rn: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("name".into(), Value::String(c.name.clone()));
    if let Some(s) = &c.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    m.insert(
        "advertisingChannelType".into(),
        Value::String(c.advertising_channel_type.clone()),
    );
    if let Some(s) = &c.advertising_channel_sub_type {
        m.insert(
            "advertisingChannelSubType".into(),
            Value::String(s.clone()),
        );
    }
    m.insert("campaignBudget".into(), Value::String(budget_rn.to_string()));
    put_tracking_all(&mut m, &c.final_url_suffix, &c.custom_parameters);
    let eu_political = c
        .contains_eu_political_advertising
        .clone()
        .unwrap_or_else(|| "DOES_NOT_CONTAIN_EU_POLITICAL_ADVERTISING".to_string());
    m.insert(
        "containsEuPoliticalAdvertising".into(),
        Value::String(eu_political),
    );
    if let Some(d) = &c.start_date {
        m.insert("startDateTime".into(), Value::String(start_date_time(d)));
    }
    if let Some(d) = &c.end_date {
        m.insert("endDateTime".into(), Value::String(end_date_time(d)));
    }
    if let Some((field, body)) = bidding_strategy_value(c) {
        m.insert(field.into(), body);
    }
    if let Some(ns) = &c.network_settings {
        let mut sub = Map::new();
        for (field, json) in crate::schema::NETWORK_SETTINGS_FIELDS {
            if let Some(v) = ns.get(field) {
                sub.insert((*json).into(), Value::Bool(v));
            }
        }
        m.insert("networkSettings".into(), Value::Object(sub));
    }
    if let Some(g) = &c.geo_target_type_setting {
        let mut sub = Map::new();
        for (field, json) in crate::schema::GEO_TARGET_TYPE_FIELDS {
            if let Some(v) = g.get(field) {
                sub.insert((*json).into(), Value::String(v.to_string()));
            }
        }
        if !sub.is_empty() {
            m.insert("geoTargetTypeSetting".into(), Value::Object(sub));
        }
    }
    let mut inventory = Map::new();
    for (field, json) in crate::schema::VIDEO_AD_INVENTORY_FIELDS {
        if let Some(v) = c.video_ad_inventory(field) {
            inventory.insert((*json).into(), Value::Bool(v));
        }
    }
    if !inventory.is_empty() {
        m.insert(
            "videoCampaignSettings".into(),
            json!({ "videoAdInventoryControl": Value::Object(inventory) }),
        );
    }
    if !c.frequency_caps.is_empty() {
        m.insert("frequencyCaps".into(), frequency_caps_value(c));
    }
    if c.asset_automation_settings.as_ref().is_some_and(|a| !a.is_empty()) {
        m.insert("assetAutomationSettings".into(), asset_automation_value(c));
    }
    if let Some(v) = c.ai_max_setting.as_ref().and_then(|a| a.enable_ai_max) {
        m.insert("aiMaxSetting".into(), json!({ "enableAiMax": v }));
    }
    // Create-only: the field is immutable, so the update path never carries it
    // and drift is reported by `campaign_immutable_warnings` instead.
    if let Some(v) = c
        .demand_gen_campaign_settings
        .as_ref()
        .and_then(|s| s.upgraded_targeting)
    {
        m.insert(
            "demandGenCampaignSettings".into(),
            json!({ "upgradedTargeting": v }),
        );
    }
    if let Some(v) = dynamic_search_ads_value(c) {
        m.insert("dynamicSearchAdsSetting".into(), v);
    }
    if let Some(t) = &c.targeting_setting {
        m.insert("targetingSetting".into(), targeting_setting_value(Some(t)));
    }
    Value::Object(m)
}

/// The declared DSA setting as the API's message, or `None` when the file
/// declares no block at all.
fn dynamic_search_ads_value(c: &JsonCampaign) -> Option<Value> {
    let d = c.dynamic_search_ads_setting.as_ref()?;
    let mut sub = Map::new();
    if let Some(v) = &d.domain_name {
        sub.insert("domainName".into(), Value::String(v.clone()));
    }
    if let Some(v) = &d.language_code {
        sub.insert("languageCode".into(), Value::String(v.clone()));
    }
    if let Some(v) = d.use_supplied_urls_only {
        sub.insert("useSuppliedUrlsOnly".into(), Value::Bool(v));
    }
    (!sub.is_empty()).then(|| Value::Object(sub))
}

/// The declared automations as the API's repeated `(type, status)` list. The
/// campaign's whole opt-in state, since Google keeps only what the body carries.
fn asset_automation_value(c: &JsonCampaign) -> Value {
    Value::Array(
        c.asset_automation_list()
            .into_iter()
            .map(|(ty, status)| {
                json!({ "assetAutomationType": ty, "assetAutomationStatus": status })
            })
            .collect(),
    )
}

/// The campaign's chosen `campaign_bidding_strategy` member as a
/// (camelCase field, message body) pair. Setting one member of the `oneof`
/// clears the rest, so this is also the whole body of a strategy switch — the
/// mask it rides with comes from [`campaign_update_mask`].
fn bidding_strategy_value(c: &JsonCampaign) -> Option<(&'static str, Value)> {
    let body = match c.bidding_strategy()? {
        "manual_cpc" => {
            let mut sub = Map::new();
            if let Some(e) = c.manual_cpc.as_ref().and_then(|m| m.enhanced_cpc_enabled) {
                sub.insert("enhancedCpcEnabled".into(), Value::Bool(e));
            }
            return Some(("manualCpc", Value::Object(sub)));
        }
        "manual_cpm" => ("manualCpm", json!({})),
        "manual_cpv" => ("manualCpv", json!({})),
        "target_cpm" => ("targetCpm", json!({})),
        "target_cpv" => ("targetCpv", json!({})),
        "target_impression_share" => {
            let mut sub = Map::new();
            if let Some(t) = &c.target_impression_share {
                if let Some(l) = &t.location {
                    sub.insert("location".into(), Value::String(l.clone()));
                }
                if let Some(f) = t.location_fraction_micros {
                    sub.insert("locationFractionMicros".into(), Value::String(f.to_string()));
                }
                if let Some(v) = t.cpc_bid_ceiling_micros {
                    sub.insert("cpcBidCeilingMicros".into(), Value::String(v.to_string()));
                }
            }
            return Some(("targetImpressionShare", Value::Object(sub)));
        }
        "target_spend" => {
            let mut sub = Map::new();
            if let Some(v) = c.target_spend.as_ref().and_then(|t| t.cpc_bid_ceiling_micros) {
                sub.insert("cpcBidCeilingMicros".into(), Value::String(v.to_string()));
            }
            return Some(("targetSpend", Value::Object(sub)));
        }
        _ => return None,
    };
    Some(body)
}

/// The whole `TargetingSetting` message: the API removes any restriction the
/// body leaves out, so there is no such thing as sending part of it. Only the
/// entries that say something a missing one would not are sent — the rest are
/// what the API assumes anyway.
fn targeting_setting_value(setting: Option<&JsonTargetingSetting>) -> Value {
    let restrictions = setting.map(JsonTargetingSetting::effective).unwrap_or_default();
    json!({
        "targetRestrictions": restrictions
            .iter()
            .map(|(dimension, bid_only)| json!({
                "targetingDimension": dimension,
                "bidOnly": bid_only,
            }))
            .collect::<Vec<_>>(),
    })
}

/// The declared `channel_controls` arm as the API body: the strategy, or every
/// selected channel spelled out — the falses too, so the message says exactly
/// which channels are off rather than leaving them to whatever the ad group
/// carried before. `None` when no arm is declared, which `validate` already
/// rejects.
fn channel_controls_value(controls: &JsonChannelControls) -> Option<Value> {
    if let Some(channels) = &controls.selected_channels {
        let mut sub = Map::new();
        for (field, json) in crate::schema::DEMAND_GEN_SELECTED_CHANNEL_FIELDS {
            sub.insert(
                (*json).into(),
                Value::Bool(channels.get(field).unwrap_or(false)),
            );
        }
        return Some(json!({ "selectedChannels": Value::Object(sub) }));
    }
    controls
        .channel_strategy
        .as_ref()
        .map(|s| json!({ "channelStrategy": s }))
}

/// The update-mask paths that reach the declared arm. Google refuses a mask
/// naming a message field that carries subfields (issue #120), so the selected
/// arm lists all seven booleans — which also clears whichever channels the
/// body turns off — and the strategy arm names the enum leaf.
fn channel_controls_mask_paths(controls: &JsonChannelControls) -> Vec<String> {
    if controls.selected_channels.is_some() {
        return crate::schema::DEMAND_GEN_SELECTED_CHANNEL_FIELDS
            .iter()
            .map(|(field, _)| {
                format!("demand_gen_ad_group_settings.channel_controls.selected_channels.{field}")
            })
            .collect();
    }
    vec!["demand_gen_ad_group_settings.channel_controls.channel_strategy".to_string()]
}

fn frequency_caps_value(c: &JsonCampaign) -> Value {
    Value::Array(
        c.frequency_caps
            .iter()
            .map(|f| {
                json!({
                    "key": {
                        "level": f.level_or_default(),
                        "eventType": f.event_type,
                        "timeUnit": f.time_unit,
                        "timeLength": f.time_length,
                    },
                    "cap": f.cap,
                })
            })
            .collect(),
    )
}

fn ad_group_create(g: &JsonAdGroup, resource_name: &str, campaign_rn: &str) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("name".into(), Value::String(g.name.clone()));
    m.insert("campaign".into(), Value::String(campaign_rn.to_string()));
    if let Some(s) = &g.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    if let Some(t) = &g.ty {
        m.insert("type".into(), Value::String(t.clone()));
    }
    for (field, json) in crate::schema::AD_GROUP_BID_FIELDS {
        if let Some(c) = g.bid(field) {
            m.insert((*json).into(), Value::String(c.to_string()));
        }
    }
    if let Some(t) = &g.targeting_setting {
        m.insert("targetingSetting".into(), targeting_setting_value(Some(t)));
    }
    if let Some(v) = g
        .ai_max_ad_group_setting
        .as_ref()
        .and_then(|a| a.disable_search_term_matching)
    {
        m.insert(
            "aiMaxAdGroupSetting".into(),
            json!({ "disableSearchTermMatching": v }),
        );
    }
    // Create only — the setting is immutable, so it never reaches an update.
    if let Some(v) = g
        .audience_setting
        .as_ref()
        .and_then(|a| a.use_audience_grouped)
    {
        m.insert(
            "audienceSetting".into(),
            json!({ "useAudienceGrouped": v }),
        );
    }
    if let Some(v) = g
        .demand_gen_ad_group_settings
        .as_ref()
        .and_then(|s| s.channel_controls.as_ref())
        .and_then(channel_controls_value)
    {
        m.insert(
            "demandGenAdGroupSettings".into(),
            json!({ "channelControls": v }),
        );
    }
    put_tracking_all(&mut m, &g.final_url_suffix, &g.custom_parameters);
    Value::Object(m)
}

fn ad_group_ad_create(
    a: &JsonAdGroupAd,
    resource_name: &str,
    ag_rn: &str,
    assets: &AdAssetRefs,
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    m.insert("adGroup".into(), Value::String(ag_rn.to_string()));
    if let Some(s) = &a.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    m.insert("ad".into(), ad_value(&a.ad, assets));
    Value::Object(m)
}

/// Resource names of the assets an ad's creative references, in declaration
/// order.
#[derive(Default)]
struct AdAssetRefs {
    videos: Vec<String>,
    logo_images: Vec<String>,
    call_to_actions: Vec<String>,
}

/// Resolve every asset reference an ad's creative carries. `None` means the ad
/// cannot be built — the reasons are already recorded in `errors`.
fn resolve_ad_assets(
    refs: &HashMap<String, String>,
    a: &JsonAdGroupAd,
    errors: &mut Vec<PlanBuildError>,
) -> Option<AdAssetRefs> {
    if a.ad.video_ad.is_some() {
        // Not a model gap: `Ad.video_ad` is what a UI-built VIDEO creative is,
        // and the channel refuses every create. Saying so here beats letting
        // Google reject the op and take the whole atomic batch with it.
        errors.push(PlanBuildError {
            address: a.id.clone(),
            message: format!(
                "a video_ad creative cannot be created — {}. Declare it to adopt the ad that \
                 is already live (bidsmith claims it by bidsmith:address label, else by body); \
                 use demand_gen_video_responsive_ad for a creative bidsmith can create",
                crate::schema::VIDEO_IS_READ_ONLY,
            ),
        });
        return None;
    }
    if a.ad.video_responsive_ad.is_some() {
        // v24 made business name and logo images Required on this ad type and
        // the block models neither — every create it could emit would be
        // refused. Nothing to reopen: the VIDEO channel refuses every mutate.
        errors.push(PlanBuildError {
            address: a.id.clone(),
            message: "a video_responsive_ad creative cannot be created — since Google Ads API \
                      v24 it requires a business name and logo images, which this block does \
                      not model. Declare it to adopt the ad that is already live (bidsmith \
                      claims it by bidsmith:address label, else by body), or build the ad in \
                      the Google Ads UI"
                .to_string(),
        });
        return None;
    }
    let Some(dg) = &a.ad.demand_gen_video_responsive_ad else {
        return Some(AdAssetRefs::default());
    };
    let mut ok = true;
    if dg.business_name.is_none() {
        errors.push(PlanBuildError {
            address: a.id.clone(),
            message: "demand_gen_video_responsive_ad needs business_name to be created — \
                      the Google Ads API requires the advertiser/brand name on this ad type"
                .to_string(),
        });
        ok = false;
    }
    if dg.logo_images.is_empty() {
        errors.push(PlanBuildError {
            address: a.id.clone(),
            message: "demand_gen_video_responsive_ad needs logo_images to be created — the \
                      Google Ads API requires 1 to 5 square logo images (at least 128x128, \
                      1:1) on this ad type. Point it at a google_ads_image_asset naming an \
                      image already in the account's asset library, or run `bidsmith refresh \
                      -d` to render the logos of an ad that is already live"
                .to_string(),
        });
        ok = false;
    }
    let mut out = AdAssetRefs::default();
    for (field, addresses, into) in [
        ("videos", &dg.videos, &mut out.videos),
        ("logo_images", &dg.logo_images, &mut out.logo_images),
        ("call_to_actions", &dg.call_to_actions, &mut out.call_to_actions),
    ] {
        for address in addresses {
            match resolve(refs, address, &a.id, field, errors) {
                Some(rn) => into.push(rn),
                None => ok = false,
            }
        }
    }
    ok.then_some(out)
}

fn ad_value(ad: &JsonAd, assets: &AdAssetRefs) -> Value {
    let mut m = Map::new();
    if let Some(n) = &ad.name {
        m.insert("name".into(), Value::String(n.clone()));
    }
    let urls: Vec<Value> = ad.final_urls.iter().cloned().map(Value::String).collect();
    m.insert("finalUrls".into(), Value::Array(urls));
    if !ad.final_mobile_urls.is_empty() {
        let urls: Vec<Value> = ad.final_mobile_urls.iter().cloned().map(Value::String).collect();
        m.insert("finalMobileUrls".into(), Value::Array(urls));
    }
    if let Some(u) = &ad.display_url {
        m.insert("displayUrl".into(), Value::String(u.clone()));
    }
    put_tracking_all(&mut m, &ad.final_url_suffix, &ad.custom_parameters);
    if let Some(rsa) = &ad.responsive_search_ad {
        m.insert("responsiveSearchAd".into(), rsa_value(rsa));
    }
    if let Some(dg) = &ad.demand_gen_video_responsive_ad {
        m.insert(
            "demandGenVideoResponsiveAd".into(),
            demand_gen_video_ad_value(dg, assets),
        );
    }
    Value::Object(m)
}

fn demand_gen_video_ad_value(dg: &JsonDemandGenVideoResponsiveAd, assets: &AdAssetRefs) -> Value {
    let mut m = Map::new();
    insert_ad_text_list(&mut m, "headlines", &dg.headlines);
    insert_ad_text_list(&mut m, "longHeadlines", &dg.long_headlines);
    insert_ad_text_list(&mut m, "descriptions", &dg.descriptions);
    for (key, rns) in [
        ("videos", &assets.videos),
        ("logoImages", &assets.logo_images),
        ("callToActions", &assets.call_to_actions),
    ] {
        if !rns.is_empty() {
            m.insert(key.to_string(), asset_refs(rns));
        }
    }
    if let Some(b) = &dg.breadcrumb1 {
        m.insert("breadcrumb1".into(), Value::String(b.clone()));
    }
    if let Some(b) = &dg.breadcrumb2 {
        m.insert("breadcrumb2".into(), Value::String(b.clone()));
    }
    if let Some(n) = &dg.business_name {
        m.insert("businessName".into(), json!({ "text": n }));
    }
    Value::Object(m)
}

fn insert_ad_text_list(m: &mut Map<String, Value>, key: &str, texts: &[String]) {
    if texts.is_empty() {
        return;
    }
    let items: Vec<Value> = texts.iter().map(|t| json!({ "text": t })).collect();
    m.insert(key.to_string(), Value::Array(items));
}

/// `AdVideoAsset` / `AdImageAsset` / `AdCallToActionAsset` are the same shape
/// on the wire: a resource name under `asset`.
fn asset_refs(rns: &[String]) -> Value {
    Value::Array(rns.iter().map(|rn| json!({ "asset": rn })).collect())
}

fn rsa_value(rsa: &JsonResponsiveSearchAd) -> Value {
    let mut m = Map::new();
    let headlines: Vec<Value> = rsa.headlines.iter().map(asset_value).collect();
    let descriptions: Vec<Value> = rsa.descriptions.iter().map(asset_value).collect();
    m.insert("headlines".into(), Value::Array(headlines));
    m.insert("descriptions".into(), Value::Array(descriptions));
    if let Some(p) = &rsa.path1 {
        m.insert("path1".into(), Value::String(p.clone()));
    }
    if let Some(p) = &rsa.path2 {
        m.insert("path2".into(), Value::String(p.clone()));
    }
    Value::Object(m)
}

fn asset_value(asset: &JsonRsaAsset) -> Value {
    let mut m = Map::new();
    m.insert("text".into(), Value::String(asset.text.clone()));
    if let Some(p) = &asset.pin {
        m.insert("pinnedField".into(), Value::String(p.clone()));
    }
    Value::Object(m)
}

fn ad_group_criterion_create(
    cr: &JsonAdGroupCriterion,
    ag_rn: &str,
    audience_rn: Option<String>,
) -> Value {
    // No resourceName: a constant-backed criterion (language, location,
    // demographics, …) must carry the constant's own id in its composite
    // resource name, so a pinned temp id is rejected as INCONSISTENT_FIELD_VALUES.
    let mut m = Map::new();
    m.insert("adGroup".into(), Value::String(ag_rn.to_string()));
    if let Some(s) = &cr.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    if let Some(n) = cr.negative {
        m.insert("negative".into(), Value::Bool(n));
    }
    if let Some(c) = cr.cpc_bid_micros {
        m.insert("cpcBidMicros".into(), Value::String(c.to_string()));
    }
    if let Some(bm) = cr.bid_modifier {
        if let Some(n) = serde_json::Number::from_f64(bm) {
            m.insert("bidModifier".into(), Value::Number(n));
        }
    }
    insert_criterion(&mut m, &cr.target, audience_rn);
    Value::Object(m)
}

fn campaign_criterion_create(
    cr: &JsonCampaignCriterion,
    camp_rn: &str,
    audience_rn: Option<String>,
) -> Value {
    // No resourceName: a pinned composite id re-claims the new campaign's temp id, which the API rejects as a duplicate.
    let mut m = Map::new();
    m.insert("campaign".into(), Value::String(camp_rn.to_string()));
    if let Some(s) = &cr.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    if let Some(n) = cr.negative {
        m.insert("negative".into(), Value::Bool(n));
    }
    if let Some(bm) = cr.bid_modifier {
        if let Some(n) = serde_json::Number::from_f64(bm) {
            m.insert("bidModifier".into(), Value::Number(n));
        }
    }
    insert_criterion(&mut m, &cr.target, audience_rn);
    Value::Object(m)
}

/// The criterion `oneof` on a create op — the same wire shape on both criterion
/// services. `audience_rn` is the already-resolved resource name of whichever
/// audience message the `audience` block named.
fn insert_criterion(m: &mut Map<String, Value>, cr: &JsonCriterion, audience_rn: Option<String>) {
    if let Some(kw) = &cr.keyword {
        let mut sub = Map::new();
        sub.insert("text".into(), Value::String(kw.text.clone()));
        sub.insert("matchType".into(), Value::String(kw.match_type.clone()));
        m.insert("keyword".into(), Value::Object(sub));
    }
    if let Some(loc) = &cr.location {
        let mut sub = Map::new();
        sub.insert(
            "geoTargetConstant".into(),
            Value::String(loc.geo_target_constant.clone()),
        );
        m.insert("location".into(), Value::Object(sub));
    }
    if let Some(lang) = &cr.language {
        let mut sub = Map::new();
        sub.insert(
            "languageConstant".into(),
            Value::String(lang.language_constant.clone()),
        );
        m.insert("language".into(), Value::Object(sub));
    }
    if let Some(prox) = &cr.proximity {
        let mut sub = Map::new();
        let mut geo = Map::new();
        geo.insert(
            "latitudeInMicroDegrees".into(),
            Value::Number(to_micro_degrees(prox.latitude).into()),
        );
        geo.insert(
            "longitudeInMicroDegrees".into(),
            Value::Number(to_micro_degrees(prox.longitude).into()),
        );
        sub.insert("geoPoint".into(), Value::Object(geo));
        sub.insert(
            "radius".into(),
            serde_json::Number::from_f64(prox.radius)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        );
        sub.insert(
            "radiusUnits".into(),
            Value::String(prox.radius_units.clone()),
        );
        m.insert("proximity".into(), Value::Object(sub));
    }
    if let Some(sched) = &cr.ad_schedule {
        let mut sub = Map::new();
        sub.insert("dayOfWeek".into(), Value::String(sched.day_of_week.clone()));
        sub.insert("startHour".into(), Value::Number(sched.start_hour.into()));
        sub.insert(
            "startMinute".into(),
            Value::String(sched.start_minute.clone()),
        );
        sub.insert("endHour".into(), Value::Number(sched.end_hour.into()));
        sub.insert("endMinute".into(), Value::String(sched.end_minute.clone()));
        m.insert("adSchedule".into(), Value::Object(sub));
    }
    if let Some(dev) = &cr.device {
        let mut sub = Map::new();
        sub.insert("type".into(), Value::String(dev.ty.clone()));
        m.insert("device".into(), Value::Object(sub));
    }
    if let Some(c) = &cr.youtube_channel {
        m.insert("youtubeChannel".into(), json!({ "channelId": c.channel_id }));
    }
    if let Some(v) = &cr.youtube_video {
        m.insert("youtubeVideo".into(), json!({ "videoId": v.video_id }));
    }
    if let Some(t) = &cr.topic {
        m.insert("topic".into(), json!({ "topicConstant": t.topic_constant }));
    }
    if let Some(p) = &cr.placement {
        m.insert("placement".into(), json!({ "url": p.url }));
    }
    if let Some(u) = &cr.user_interest {
        m.insert(
            "userInterest".into(),
            json!({ "userInterestCategory": u.user_interest_category }),
        );
    }
    if let Some(a) = &cr.age_range {
        m.insert("ageRange".into(), json!({ "type": a.ty }));
    }
    if let Some(g) = &cr.gender {
        m.insert("gender".into(), json!({ "type": g.ty }));
    }
    if let Some(p) = &cr.parental_status {
        m.insert("parentalStatus".into(), json!({ "type": p.ty }));
    }
    if let Some(i) = &cr.income_range {
        m.insert("incomeRange".into(), json!({ "type": i.ty }));
    }
    if let (Some((field, _)), Some(rn)) = (
        cr.audience.as_ref().and_then(JsonAudience::source),
        &audience_rn,
    ) {
        let (wrapper, inner) = match field {
            "custom_audience" => ("customAudience", "customAudience"),
            "user_list" => ("userList", "userList"),
            "combined_audience" => ("combinedAudience", "combinedAudience"),
            _ => ("audience", "audience"),
        };
        m.insert(wrapper.into(), json!({ inner: rn }));
    }
}

fn with_resource_name(mut body: Map<String, Value>, rn: &str) -> Value {
    body.insert("resourceName".into(), Value::String(rn.to_string()));
    Value::Object(body)
}

/// Every dimension is a whole repeated field, so an update sends the same body a
/// create does and the mask names only the two paths that carry them: whichever
/// bidsmith attribute drifted, the API takes the dimension it lives in entire.
fn audience_update_mask(fields: &[String]) -> Vec<&'static str> {
    let mut mask: Vec<&'static str> = Vec::new();
    for f in fields {
        let path = match f.as_str() {
            "description" => "description",
            "excluded_user_lists" => "exclusion_dimension",
            "segments" | "age_ranges" | "genders" | "parental_statuses" | "income_ranges" => {
                "dimensions"
            }
            _ => continue,
        };
        if !mask.contains(&path) {
            mask.push(path);
        }
    }
    mask
}

/// One `AudienceDimension` per axis declared. `AGE_RANGE_UNDETERMINED` and each
/// axis's `UNDETERMINED` member are the dimension's `include_undetermined` flag
/// rather than list entries — the API states "users we could not classify" that
/// way, and folding it into the enum list keeps one vocabulary per axis.
fn audience_body(
    a: &JsonGroupedAudience,
    refs: &HashMap<String, String>,
    errors: &mut Vec<PlanBuildError>,
) -> Option<Map<String, Value>> {
    let mut m = Map::new();
    m.insert("name".into(), Value::String(a.name.clone()));
    if let Some(d) = &a.description {
        m.insert("description".into(), Value::String(d.clone()));
    }

    let mut dimensions: Vec<Value> = Vec::new();
    let mut segments: Vec<Value> = Vec::new();
    for s in &a.segments {
        let Some((bidsmith, wrapper, field, value)) = s.payload() else {
            continue;
        };
        let value = if bidsmith == "custom_audience" {
            resolve_ref_or_literal(refs, value, &a.id, bidsmith, errors)?
        } else {
            value.to_string()
        };
        segments.push(json!({ wrapper: { field: value } }));
    }
    if !segments.is_empty() {
        dimensions.push(json!({ "audienceSegments": { "segments": segments } }));
    }

    let (ages, age_undetermined) = split_undetermined(&a.age_ranges, "AGE_RANGE_UNDETERMINED");
    let ranges: Vec<Value> = ages
        .iter()
        .filter_map(|ty| crate::schema::age_range_bounds(ty))
        .map(|(min, max)| match max {
            Some(max) => json!({ "minAge": min, "maxAge": max }),
            None => json!({ "minAge": min }),
        })
        .collect();
    if !ranges.is_empty() || age_undetermined {
        dimensions.push(json!({
            "age": undetermined_dimension("ageRanges", Value::Array(ranges), age_undetermined)
        }));
    }
    for (values, undetermined, wrapper, field) in [
        (&a.genders, "UNDETERMINED", "gender", "genders"),
        (
            &a.parental_statuses,
            "UNDETERMINED",
            "parentalStatus",
            "parentalStatuses",
        ),
        (
            &a.income_ranges,
            "INCOME_RANGE_UNDETERMINED",
            "householdIncome",
            "incomeRanges",
        ),
    ] {
        let (kept, include) = split_undetermined(values, undetermined);
        if kept.is_empty() && !include {
            continue;
        }
        let list = kept.iter().map(|s| Value::String(s.to_string())).collect();
        dimensions.push(json!({
            wrapper: undetermined_dimension(field, Value::Array(list), include)
        }));
    }
    m.insert("dimensions".into(), Value::Array(dimensions));

    if !a.excluded_user_lists.is_empty() {
        let exclusions: Vec<Value> = a
            .excluded_user_lists
            .iter()
            .map(|rn| json!({ "userList": { "userList": rn } }))
            .collect();
        m.insert(
            "exclusionDimension".into(),
            json!({ "exclusions": exclusions }),
        );
    }
    Some(m)
}

/// The declared values minus the axis's "we could not tell" member, and whether
/// it was there.
fn split_undetermined<'a>(values: &'a [String], undetermined: &str) -> (Vec<&'a str>, bool) {
    let mut kept: Vec<&str> = Vec::new();
    let mut include = false;
    for v in values {
        if v == undetermined {
            include = true;
        } else {
            kept.push(v.as_str());
        }
    }
    (kept, include)
}

fn undetermined_dimension(field: &str, values: Value, include: bool) -> Value {
    let mut m = Map::new();
    if values.as_array().is_some_and(|a| !a.is_empty()) {
        m.insert(field.to_string(), values);
    }
    if include {
        m.insert("includeUndetermined".into(), Value::Bool(true));
    }
    Value::Object(m)
}

// "No resource name is expected for the new custom audience" — this service
// has no temp-id mechanism to claim one with.
fn custom_audience_create(a: &JsonCustomAudience) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), Value::String(a.name.clone()));
    if let Some(d) = &a.description {
        m.insert("description".into(), Value::String(d.clone()));
    }
    if let Some(t) = &a.ty {
        m.insert("type".into(), Value::String(t.clone()));
    }
    if let Some(s) = &a.status {
        m.insert("status".into(), Value::String(s.clone()));
    }
    m.insert("members".into(), custom_audience_members_value(a));
    Value::Object(m)
}

fn custom_audience_update_body(
    a: &JsonCustomAudience,
    resource_name: &str,
    fields: &[String],
) -> Value {
    let mut m = Map::new();
    m.insert("resourceName".into(), Value::String(resource_name.to_string()));
    for f in fields {
        match f.as_str() {
            "description" => {
                if let Some(d) = &a.description {
                    m.insert("description".into(), Value::String(d.clone()));
                }
            }
            "status" => {
                if let Some(s) = &a.status {
                    m.insert("status".into(), Value::String(s.clone()));
                }
            }
            // A repeated field is replaced wholesale; an empty list clears it.
            "members" => {
                m.insert("members".into(), custom_audience_members_value(a));
            }
            _ => {}
        }
    }
    Value::Object(m)
}

fn custom_audience_members_value(a: &JsonCustomAudience) -> Value {
    Value::Array(
        a.members
            .iter()
            .filter_map(|m| {
                let (field, member_type, value) = m.payload()?;
                let key = match field {
                    "place_category" => "placeCategory",
                    other => other,
                };
                Some(json!({ "memberType": member_type, key: value }))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::diff::{
        Action, ClaimPlanEntry, DiffReport, FieldChange, LabelPlanEntry, ResourceDiff,
    };

    /// The unified batch as it looks when no custom audience had to be created
    /// first — the shape every case but the custom-audience tests exercises.
    fn build_mutate_with_diff(
        input: &ExportInput,
        report: &DiffReport,
        validate_only: bool,
    ) -> Result<PlanBody, Vec<PlanBuildError>> {
        super::build_mutate_with_diff(input, report, validate_only, &HashMap::new())
    }

    fn create_diff(address: &str, kind: &'static str) -> ResourceDiff {
        ResourceDiff {
            address: address.to_string(),
            kind,
            action: Action::Create,
        }
    }

    fn expect_plan(result: Result<PlanBody, Vec<PlanBuildError>>) -> PlanBody {
        match result {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        }
    }

    fn update_diff(address: &str, kind: &'static str, fields: &[&str]) -> ResourceDiff {
        ResourceDiff {
            address: address.to_string(),
            kind,
            action: Action::Update {
                live_id: "42".to_string(),
                changed_fields: fields.iter().map(|f| FieldChange::named(f)).collect(),
            },
        }
    }

    fn noop_diff(address: &str, kind: &'static str, live_id: &str) -> ResourceDiff {
        ResourceDiff {
            address: address.to_string(),
            kind,
            action: Action::NoOp { live_id: live_id.to_string() },
        }
    }

    fn report_of(diffs: Vec<ResourceDiff>) -> DiffReport {
        let update_count = diffs
            .iter()
            .filter(|d| matches!(d.action, Action::Update { .. }))
            .count();
        let noop_count = diffs
            .iter()
            .filter(|d| matches!(d.action, Action::NoOp { .. }))
            .count();
        DiffReport { diffs, update_count, noop_count, ..Default::default() }
    }

    #[test]
    fn an_rsa_edit_splits_into_an_ad_op_and_a_status_op() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "ad_group_ads": [{
                "id": "m.ad", "ad_group": "m.g", "status": "PAUSED",
                "ad": {
                    "final_urls": ["https://example.com/landing/"],
                    "responsive_search_ad": {
                        "headlines": [
                            {"text": "Blue Widgets", "pin": "HEADLINE_1"},
                            {"text": "Order Online"}
                        ],
                        "descriptions": [{"text": "Premium widgets."}],
                        "path1": "widgets"
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![
            noop_diff("m.g", "ad_group", "600"),
            ad_update_diff(
                "m.ad",
                &[
                    "status",
                    "ad.final_urls",
                    "ad.responsive_search_ad.headlines",
                    "ad.responsive_search_ad.path2",
                ],
            ),
        ]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));

        let status_ops = ops_named(&plan, "adGroupAdOperation");
        assert_eq!(status_ops.len(), 1);
        let status = &status_ops[0]["adGroupAdOperation"];
        assert_eq!(status["updateMask"], json!("status"));
        assert_eq!(
            status["update"],
            json!({"resourceName": "customers/100/adGroupAds/600~42", "status": "PAUSED"})
        );

        let ad_ops = ops_named(&plan, "adOperation");
        assert_eq!(ad_ops.len(), 1);
        let ad = &ad_ops[0]["adOperation"];
        assert_eq!(
            ad["updateMask"],
            json!("final_urls,responsive_search_ad.headlines,responsive_search_ad.path2")
        );
        assert_eq!(
            ad["update"],
            json!({
                "resourceName": "customers/100/ads/42",
                "finalUrls": ["https://example.com/landing/"],
                "responsiveSearchAd": {
                    "headlines": [
                        {"text": "Blue Widgets", "pinnedField": "HEADLINE_1"},
                        {"text": "Order Online"}
                    ],
                    "path2": null
                }
            }),
            "only the masked fields travel; an absent path clears as null"
        );
        // Both operations answer for the one address when results are mapped back.
        assert_eq!(
            plan.operations.iter().filter(|o| o.address == "m.ad").count(),
            2
        );
    }

    #[test]
    fn a_custom_parameters_update_uses_the_api_field_name_in_its_mask() {
        // bidsmith spells it `custom_parameters`; the mask path Google expects
        // is `url_custom_parameters`, and a wrong path silently no-ops.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "C", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b",
                "final_url_suffix": "utm_source=google",
                "custom_parameters": [{"key": "region", "value": "eu"}]
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![
            noop_diff("m.b", "campaign_budget", "500"),
            update_diff("m.c", "campaign", &["final_url_suffix", "custom_parameters"]),
        ]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let op = plan.body["mutateOperations"]
            .as_array()
            .expect("ops")
            .iter()
            .find(|o| o.get("campaignOperation").is_some())
            .expect("a campaign op");
        let campaign = &op["campaignOperation"];
        assert_eq!(
            campaign["updateMask"],
            json!("final_url_suffix,url_custom_parameters")
        );
        assert_eq!(campaign["update"]["finalUrlSuffix"], json!("utm_source=google"));
        assert_eq!(
            campaign["update"]["urlCustomParameters"],
            json!([{"key": "region", "value": "eu"}])
        );
    }

    #[test]
    fn a_flight_date_update_speaks_the_api_date_time_dialect() {
        // The `.bid` file says `end_date = "2026-12-31"`; since v23 the API
        // field is `end_date_time` and wants "yyyy-MM-dd HH:mm:ss", with the
        // day edges standing in for daily granularity.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "C", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b",
                "start_date": "2026-09-01",
                "end_date": "2026-12-31"
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![
            noop_diff("m.b", "campaign_budget", "500"),
            update_diff("m.c", "campaign", &["start_date", "end_date"]),
        ]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let op = plan.body["mutateOperations"]
            .as_array()
            .expect("ops")
            .iter()
            .find(|o| o.get("campaignOperation").is_some())
            .expect("a campaign op");
        let campaign = &op["campaignOperation"];
        assert_eq!(campaign["updateMask"], json!("start_date_time,end_date_time"));
        assert_eq!(
            campaign["update"]["startDateTime"],
            json!("2026-09-01 00:00:00")
        );
        assert_eq!(
            campaign["update"]["endDateTime"],
            json!("2026-12-31 23:59:59")
        );
    }

    fn ad_update_diff(address: &str, fields: &[&str]) -> ResourceDiff {
        ResourceDiff {
            address: address.to_string(),
            kind: "ad_group_ad",
            action: Action::Update {
                live_id: "600~42".to_string(),
                changed_fields: fields.iter().map(|f| FieldChange::named(f)).collect(),
            },
        }
    }

    fn ops_named<'a>(plan: &'a PlanBody, envelope: &str) -> Vec<&'a Value> {
        plan.body["mutateOperations"]
            .as_array()
            .expect("ops")
            .iter()
            .filter(|o| o.get(envelope).is_some())
            .collect()
    }

    #[test]
    fn an_ads_tracking_update_reaches_into_the_ad_rather_than_recreating_it() {
        // `AdGroupAd.ad` is immutable ("Field 'ad.final_url_suffix' cannot be
        // modified by 'UPDATE' operation"); the ad is edited through AdService.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "ad_group_ads": [{
                "id": "m.ad", "ad_group": "m.g",
                "ad": {
                    "final_urls": ["https://example.com"],
                    "custom_parameters": [{"key": "slug", "value": "rsa_b"}]
                }
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![
            noop_diff("m.g", "ad_group", "600"),
            ad_update_diff("m.ad", &["ad.custom_parameters"]),
        ]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        assert!(ops_named(&plan, "adGroupAdOperation").is_empty(), "nothing on the AdGroupAd");
        let ops = ops_named(&plan, "adOperation");
        assert_eq!(ops.len(), 1);
        let ad = &ops[0]["adOperation"];
        assert_eq!(ad["updateMask"], json!("url_custom_parameters"));
        assert_eq!(ad["update"]["resourceName"], json!("customers/100/ads/42"));
        assert_eq!(
            ad["update"]["urlCustomParameters"],
            json!([{"key": "slug", "value": "rsa_b"}])
        );
        assert!(
            ad["update"]["ad"].get("responsiveSearchAd").is_none(),
            "the creative is untouched: {ad}"
        );
    }

    fn campaign_with_caps(caps: Value) -> ExportInput {
        serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "V", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b", "frequency_caps": caps
            }]
        }))
        .expect("valid ExportInput")
    }

    fn campaign_bidding(channel: &str, bidding: Value) -> ExportInput {
        let mut campaign = json!({
            "id": "m.c", "name": "V", "advertising_channel_type": channel,
            "campaign_budget": "m.b"
        });
        for (k, v) in bidding.as_object().unwrap() {
            campaign[k] = v.clone();
        }
        serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [campaign]
        }))
        .expect("valid ExportInput")
    }

    fn video_campaign_bidding(bidding: Value) -> ExportInput {
        campaign_bidding("VIDEO", bidding)
    }

    /// A campaign whose only drift is the bidding block it declares.
    fn strategy_switch(changed_field: &str) -> DiffReport {
        DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.b".to_string(),
                    kind: "campaign_budget",
                    action: Action::NoOp { live_id: "41".to_string() },
                },
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::Update {
                        live_id: "42".to_string(),
                        changed_fields: vec![FieldChange::named(changed_field)],
                    },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 0,
            update_count: 1,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        }
    }

    fn campaign_update_op(input: &ExportInput, report: &DiffReport) -> Value {
        let plan = expect_plan(build_mutate_with_diff(input, report, true));
        plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").cloned())
            .expect("campaign update op")
    }

    #[test]
    fn a_custom_period_budget_creates_with_its_lifetime_total() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{
                "id": "m.b", "name": "Q3 Flight",
                "total_amount_micros": 91000000, "period": "CUSTOM_PERIOD"
            }]
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![create_diff("m.b", "campaign_budget")],
            create_count: 1,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let create = plan.body["mutateOperations"][0]["campaignBudgetOperation"]["create"].clone();

        assert_eq!(create["period"], "CUSTOM_PERIOD");
        assert_eq!(create["totalAmountMicros"], "91000000");
        assert!(create.get("amountMicros").is_none(), "{create}");
    }

    #[test]
    fn video_bidding_strategies_create_as_empty_messages() {
        for (field, api_field) in [
            ("manual_cpm", "manualCpm"),
            ("manual_cpv", "manualCpv"),
            ("target_cpm", "targetCpm"),
            ("target_cpv", "targetCpv"),
        ] {
            let input = video_campaign_bidding(json!({ field: {} }));
            let report = DiffReport {
                diffs: vec![
                    create_diff("m.b", "campaign_budget"),
                    create_diff("m.c", "campaign"),
                ],
                label_plans: Vec::new(),
                claim_plans: Vec::new(),
                noop_count: 0,
                create_count: 2,
                update_count: 0,
                delete_count: 0,
                adopt_count: 0,
                ..DiffReport::default()
            };
            let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
            let ops = plan.body["mutateOperations"].as_array().unwrap();
            let campaign = ops
                .iter()
                .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
                .expect("campaign create op");
            assert_eq!(campaign[api_field], json!({}), "create body: {campaign}");
            assert!(campaign.get("manualCpc").is_none(), "{field}: {campaign}");
        }
    }

    /// A strategy the API models as a field-less message is the one case where
    /// the mask can name the `oneof` member itself.
    #[test]
    fn switching_to_a_field_less_strategy_masks_the_oneof_member() {
        let op = campaign_update_op(
            &video_campaign_bidding(json!({ "target_cpv": {} })),
            &strategy_switch("target_cpv"),
        );
        assert_eq!(op["updateMask"], json!("target_cpv"));
        assert_eq!(op["update"]["targetCpv"], json!({}));
    }

    /// Google Ads rejects a mask naming a message field that has subfields, so
    /// a switch onto one has to name the subfields instead (issue #120).
    #[test]
    fn switching_to_a_strategy_with_subfields_masks_those_subfields() {
        for (bidding, mask) in [
            (json!({ "manual_cpc": {} }), "manual_cpc.enhanced_cpc_enabled"),
            (
                json!({ "manual_cpc": {"enhanced_cpc_enabled": false} }),
                "manual_cpc.enhanced_cpc_enabled",
            ),
            (json!({ "target_cpm": {} }), "target_cpm.target_frequency_goal"),
        ] {
            let field = bidding.as_object().unwrap().keys().next().unwrap().clone();
            let op = campaign_update_op(
                &campaign_bidding("SEARCH", bidding),
                &strategy_switch(&field),
            );
            assert_eq!(op["updateMask"], json!(mask), "switch to {field}: {op}");
        }
    }

    #[test]
    fn a_declared_geo_target_type_goes_out_as_its_own_leaf_path() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({ "geo_target_type_setting": {"positive_geo_target_type": "PRESENCE"} }),
            ),
            &strategy_switch("geo_target_type_setting.positive_geo_target_type"),
        );
        assert_eq!(
            op["updateMask"],
            json!("geo_target_type_setting.positive_geo_target_type")
        );
        assert_eq!(
            op["update"]["geoTargetTypeSetting"],
            json!({"positiveGeoTargetType": "PRESENCE"})
        );
    }

    #[test]
    fn a_new_campaign_creates_with_the_geo_target_types_it_declares() {
        let input = campaign_bidding(
            "SEARCH",
            json!({
                "manual_cpc": {},
                "geo_target_type_setting": {
                    "positive_geo_target_type": "PRESENCE",
                    "negative_geo_target_type": "PRESENCE",
                }
            }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["geoTargetTypeSetting"],
            json!({"positiveGeoTargetType": "PRESENCE", "negativeGeoTargetType": "PRESENCE"})
        );
    }

    #[test]
    fn a_declared_video_inventory_goes_out_as_its_own_leaf_path() {
        let op = campaign_update_op(
            &campaign_bidding(
                "DEMAND_GEN",
                json!({
                    "video_campaign_settings": {
                        "video_ad_inventory_control": {"allow_shorts": false}
                    }
                }),
            ),
            &strategy_switch(
                "video_campaign_settings.video_ad_inventory_control.allow_shorts",
            ),
        );
        assert_eq!(
            op["updateMask"],
            json!("video_campaign_settings.video_ad_inventory_control.allow_shorts")
        );
        assert_eq!(
            op["update"]["videoCampaignSettings"],
            json!({"videoAdInventoryControl": {"allowShorts": false}})
        );
    }

    /// The mask names the repeated field and the body carries every automation
    /// the block declares, because Google keeps only what the body says — the
    /// one shape in which "no automation writes copy into these ads" survives
    /// the round trip (issue #152).
    #[test]
    fn an_asset_automation_update_sends_the_whole_list() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({
                    "manual_cpc": {},
                    "asset_automation_settings": {
                        "text_asset_automation": "OPTED_OUT",
                        "final_url_expansion_text_asset_automation": "OPTED_OUT",
                    },
                }),
            ),
            &strategy_switch("asset_automation_settings"),
        );
        assert_eq!(op["updateMask"], json!("asset_automation_settings"));
        assert_eq!(
            op["update"]["assetAutomationSettings"],
            json!([
                {"assetAutomationType": "TEXT_ASSET_AUTOMATION", "assetAutomationStatus": "OPTED_OUT"},
                {"assetAutomationType": "FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION", "assetAutomationStatus": "OPTED_OUT"},
            ])
        );
    }

    #[test]
    fn a_new_campaign_creates_opted_out_of_the_automation_it_names() {
        let input = campaign_bidding(
            "SEARCH",
            json!({
                "manual_cpc": {},
                "asset_automation_settings": {"text_asset_automation": "OPTED_OUT"},
            }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["assetAutomationSettings"],
            json!([{
                "assetAutomationType": "TEXT_ASSET_AUTOMATION",
                "assetAutomationStatus": "OPTED_OUT",
            }])
        );
    }

    /// A campaign that never mentions automation must not send an empty list —
    /// that would read as "clear every opt-in" on a campaign nobody edited.
    #[test]
    fn a_campaign_without_the_block_sends_no_automation_at_all() {
        let input = campaign_bidding("SEARCH", json!({"manual_cpc": {}}));
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert!(campaign.get("assetAutomationSettings").is_none());
    }

    /// Google requires the domain and its language together, so a change to
    /// either sends the whole message and the mask limits what it applies
    /// (issue #159).
    #[test]
    fn a_dsa_update_sends_the_whole_message_under_the_changed_path() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({
                    "manual_cpc": {},
                    "dynamic_search_ads_setting": {
                        "domain_name": "example.com",
                        "language_code": "en",
                        "use_supplied_urls_only": true,
                    },
                }),
            ),
            &strategy_switch("dynamic_search_ads_setting.use_supplied_urls_only"),
        );
        assert_eq!(
            op["updateMask"],
            json!("dynamic_search_ads_setting.use_supplied_urls_only")
        );
        assert_eq!(
            op["update"]["dynamicSearchAdsSetting"],
            json!({
                "domainName": "example.com",
                "languageCode": "en",
                "useSuppliedUrlsOnly": true,
            })
        );
    }

    #[test]
    fn a_campaign_without_a_dsa_block_sends_no_dsa_setting() {
        let input = campaign_bidding("SEARCH", json!({"manual_cpc": {}}));
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert!(campaign.get("dynamicSearchAdsSetting").is_none());
    }

    /// AI Max is an ordinary scalar field inside a message, not the whole-list
    /// write asset automation is — so it goes out under its own leaf path and
    /// nothing else in the message moves with it (issue #158).
    #[test]
    fn an_ai_max_update_goes_out_as_its_own_leaf_path() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({"manual_cpc": {}, "ai_max_setting": {"enable_ai_max": false}}),
            ),
            &strategy_switch("ai_max_setting.enable_ai_max"),
        );
        assert_eq!(op["updateMask"], json!("ai_max_setting.enable_ai_max"));
        assert_eq!(
            op["update"]["aiMaxSetting"],
            json!({"enableAiMax": false})
        );
    }

    #[test]
    fn a_new_campaign_creates_with_the_ai_max_switch_it_declares() {
        let input = campaign_bidding(
            "SEARCH",
            json!({"manual_cpc": {}, "ai_max_setting": {"enable_ai_max": false}}),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(campaign["aiMaxSetting"], json!({"enableAiMax": false}));
    }

    /// Issue #168: the opt-out has to reach the wire at creation — the field is
    /// immutable, so there is no second chance.
    #[test]
    fn a_new_demand_gen_campaign_creates_with_its_targeting_level() {
        let input = campaign_bidding(
            "DEMAND_GEN",
            json!({
                "target_spend": {},
                "demand_gen_campaign_settings": {"upgraded_targeting": false}
            }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["demandGenCampaignSettings"],
            json!({"upgradedTargeting": false})
        );
    }

    #[test]
    fn an_ad_group_update_sends_its_half_of_ai_max() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "C", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{
                "id": "m.g", "name": "G", "campaign": "m.c",
                "ai_max_ad_group_setting": {"disable_search_term_matching": true}
            }],
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![
                noop_diff("m.b", "campaign_budget", "41"),
                noop_diff("m.c", "campaign", "42"),
                update_diff(
                    "m.g",
                    "ad_group",
                    &["ai_max_ad_group_setting.disable_search_term_matching"],
                ),
            ],
            noop_count: 2,
            update_count: 1,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let op = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("adGroupOperation").cloned())
            .expect("ad group update op");
        assert_eq!(
            op["updateMask"],
            json!("ai_max_ad_group_setting.disable_search_term_matching")
        );
        assert_eq!(
            op["update"]["aiMaxAdGroupSetting"],
            json!({"disableSearchTermMatching": true})
        );
    }

    fn channel_controls_input(controls: serde_json::Value) -> ExportInput {
        serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "C", "advertising_channel_type": "DEMAND_GEN",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{
                "id": "m.g", "name": "G", "campaign": "m.c",
                "demand_gen_ad_group_settings": {"channel_controls": controls}
            }],
        }))
        .expect("valid ExportInput")
    }

    fn channel_controls_update_op(input: &ExportInput) -> serde_json::Value {
        let report = DiffReport {
            diffs: vec![
                noop_diff("m.b", "campaign_budget", "41"),
                noop_diff("m.c", "campaign", "42"),
                update_diff(
                    "m.g",
                    "ad_group",
                    &["demand_gen_ad_group_settings.channel_controls"],
                ),
            ],
            noop_count: 2,
            update_count: 1,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(input, &report, true));
        plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("adGroupOperation").cloned())
            .expect("ad group update op")
    }

    /// The mask lists every selected-channel boolean — Google refuses a mask
    /// naming a message field with subfields (issue #120) — and the body spells
    /// out the falses, so the channels being turned off are in the operation
    /// rather than implied (issue #180).
    #[test]
    fn an_ad_group_update_sends_its_selected_channels() {
        let input = channel_controls_input(json!({
            "selected_channels": {"youtube_in_stream": true, "youtube_in_feed": true, "youtube_shorts": true}
        }));
        let op = channel_controls_update_op(&input);
        let mask = op["updateMask"].as_str().expect("mask");
        for (field, _) in crate::schema::DEMAND_GEN_SELECTED_CHANNEL_FIELDS {
            assert!(
                mask.contains(&format!(
                    "demand_gen_ad_group_settings.channel_controls.selected_channels.{field}"
                )),
                "{mask}"
            );
        }
        assert_eq!(
            op["update"]["demandGenAdGroupSettings"],
            json!({"channelControls": {"selectedChannels": {
                "youtubeInStream": true, "youtubeInFeed": true, "youtubeShorts": true,
                "gmail": false, "discover": false, "display": false, "maps": false
            }}})
        );
    }

    #[test]
    fn an_ad_group_update_sends_its_channel_strategy() {
        let input = channel_controls_input(json!({"channel_strategy": "ALL_OWNED_AND_OPERATED_CHANNELS"}));
        let op = channel_controls_update_op(&input);
        assert_eq!(
            op["updateMask"],
            json!("demand_gen_ad_group_settings.channel_controls.channel_strategy")
        );
        assert_eq!(
            op["update"]["demandGenAdGroupSettings"],
            json!({"channelControls": {"channelStrategy": "ALL_OWNED_AND_OPERATED_CHANNELS"}})
        );
    }

    #[test]
    fn a_new_ad_group_creates_with_its_channel_controls() {
        let input = channel_controls_input(json!({
            "selected_channels": {"youtube_in_stream": true}
        }));
        let report = DiffReport {
            diffs: vec![
                noop_diff("m.b", "campaign_budget", "41"),
                noop_diff("m.c", "campaign", "42"),
                create_diff("m.g", "ad_group"),
            ],
            noop_count: 2,
            create_count: 1,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let create = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("adGroupOperation").and_then(|o| o.get("create")))
            .expect("ad group create op");
        assert_eq!(
            create["demandGenAdGroupSettings"]["channelControls"]["selectedChannels"]
                ["youtubeInStream"],
            json!(true)
        );
        assert_eq!(
            create["demandGenAdGroupSettings"]["channelControls"]["selectedChannels"]["gmail"],
            json!(false)
        );
    }

    /// The mask names the repeated field, and the body carries the whole
    /// message: Google removes every restriction the body leaves out, so there
    /// is no such thing as updating one dimension (issue #135).
    #[test]
    fn a_target_restriction_update_sends_the_whole_setting() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({
                    "targeting_setting": {"target_restrictions": [
                        {"targeting_dimension": "AUDIENCE", "bid_only": true},
                        {"targeting_dimension": "AGE_RANGE", "bid_only": true},
                    ]}
                }),
            ),
            &strategy_switch("targeting_setting.target_restrictions"),
        );
        assert_eq!(op["updateMask"], json!("targeting_setting.target_restrictions"));
        assert_eq!(
            op["update"]["targetingSetting"],
            json!({"targetRestrictions": [
                {"targetingDimension": "AGE_RANGE", "bidOnly": true},
                {"targetingDimension": "AUDIENCE", "bidOnly": true},
            ]})
        );
    }

    /// A declared block whose entries all say what the API assumes anyway is a
    /// request to clear the list, not to leave it alone — the block's presence
    /// is what claims the field.
    #[test]
    fn an_all_default_setting_clears_the_live_restrictions() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({
                    "targeting_setting": {"target_restrictions": [
                        {"targeting_dimension": "AUDIENCE", "bid_only": false},
                    ]}
                }),
            ),
            &strategy_switch("targeting_setting.target_restrictions"),
        );
        assert_eq!(
            op["update"]["targetingSetting"],
            json!({"targetRestrictions": []})
        );
    }

    #[test]
    fn a_new_campaign_creates_with_the_video_inventory_it_declares() {
        let input = campaign_bidding(
            "DEMAND_GEN",
            json!({
                "target_cpm": {},
                "video_campaign_settings": {
                    "video_ad_inventory_control": {
                        "allow_in_stream": true,
                        "allow_shorts": false,
                    }
                },
            }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["videoCampaignSettings"],
            json!({"videoAdInventoryControl": {"allowInStream": true, "allowShorts": false}})
        );
    }

    /// The sub-type is immutable, so the create is the only chance to set it —
    /// it never appears in an update body (issue #133).
    #[test]
    fn a_new_campaign_creates_with_the_channel_sub_type_it_declares() {
        let input = campaign_bidding(
            "SEARCH",
            json!({
                "manual_cpc": {},
                "advertising_channel_sub_type": "SEARCH_MOBILE_APP",
            }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["advertisingChannelSubType"],
            json!("SEARCH_MOBILE_APP")
        );
    }

    #[test]
    fn a_new_ad_group_creates_with_the_restrictions_it_declares() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "C", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b", "manual_cpc": {}
            }],
            "ad_groups": [{
                "id": "m.g", "name": "G", "campaign": "m.c",
                "targeting_setting": {"target_restrictions": [
                    {"targeting_dimension": "AGE_RANGE", "bid_only": true},
                ]}
            }]
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
                create_diff("m.g", "ad_group"),
            ],
            create_count: 3,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let ad_group = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("adGroupOperation").and_then(|o| o.get("create")))
            .expect("ad group create op");
        assert_eq!(
            ad_group["targetingSetting"],
            json!({"targetRestrictions": [{"targetingDimension": "AGE_RANGE", "bidOnly": true}]})
        );
    }

    /// The body still carries the whole member — setting it is what clears the
    /// strategy the campaign was live on.
    #[test]
    fn switching_to_manual_cpc_still_sends_the_member_body() {
        let op = campaign_update_op(
            &campaign_bidding("SEARCH", json!({ "manual_cpc": {"enhanced_cpc_enabled": false} })),
            &strategy_switch("manual_cpc"),
        );
        assert_eq!(op["update"]["manualCpc"], json!({"enhancedCpcEnabled": false}));

        let op = campaign_update_op(
            &campaign_bidding("SEARCH", json!({ "manual_cpc": {} })),
            &strategy_switch("manual_cpc"),
        );
        assert_eq!(op["update"]["manualCpc"], json!({}));
    }

    #[test]
    fn switching_to_target_impression_share_masks_and_sends_every_subfield() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({ "target_impression_share": {
                    "location": "ANYWHERE_ON_PAGE",
                    "location_fraction_micros": 800000,
                    "cpc_bid_ceiling_micros": 500000
                } }),
            ),
            &strategy_switch("target_impression_share"),
        );
        assert_eq!(
            op["updateMask"],
            json!(
                "target_impression_share.location,\
                 target_impression_share.location_fraction_micros,\
                 target_impression_share.cpc_bid_ceiling_micros"
            )
        );
        assert_eq!(
            op["update"]["targetImpressionShare"],
            json!({
                "location": "ANYWHERE_ON_PAGE",
                "locationFractionMicros": "800000",
                "cpcBidCeilingMicros": "500000"
            })
        );
    }

    /// The masked-but-absent ceiling is what clears whatever the campaign was
    /// bidding with before, exactly like the empty `manualCpc` body.
    #[test]
    fn switching_to_target_spend_masks_its_ceiling_even_when_unset() {
        let op = campaign_update_op(
            &campaign_bidding("SEARCH", json!({ "target_spend": {} })),
            &strategy_switch("target_spend"),
        );
        assert_eq!(op["updateMask"], json!("target_spend.cpc_bid_ceiling_micros"));
        assert_eq!(op["update"]["targetSpend"], json!({}));

        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({ "target_spend": {"cpc_bid_ceiling_micros": 1100000} }),
            ),
            &strategy_switch("target_spend"),
        );
        assert_eq!(
            op["update"]["targetSpend"],
            json!({"cpcBidCeilingMicros": "1100000"})
        );
    }

    #[test]
    fn a_same_strategy_bid_ceiling_change_masks_the_leaf() {
        let op = campaign_update_op(
            &campaign_bidding(
                "SEARCH",
                json!({ "target_impression_share": {
                    "location": "TOP_OF_PAGE",
                    "location_fraction_micros": 650000,
                    "cpc_bid_ceiling_micros": 700000
                } }),
            ),
            &strategy_switch("target_impression_share.cpc_bid_ceiling_micros"),
        );
        assert_eq!(
            op["updateMask"],
            json!("target_impression_share.cpc_bid_ceiling_micros")
        );
        assert_eq!(
            op["update"]["targetImpressionShare"]["cpcBidCeilingMicros"],
            json!("700000")
        );
    }

    #[test]
    fn a_new_campaign_creates_with_the_impression_share_target_it_declares() {
        let input = campaign_bidding(
            "SEARCH",
            json!({ "target_impression_share": {
                "location": "ABSOLUTE_TOP_OF_PAGE",
                "location_fraction_micros": 400000,
                "cpc_bid_ceiling_micros": 900000
            } }),
        );
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            create_count: 2,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let campaign = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["targetImpressionShare"],
            json!({
                "location": "ABSOLUTE_TOP_OF_PAGE",
                "locationFractionMicros": "400000",
                "cpcBidCeilingMicros": "900000"
            })
        );
    }

    #[test]
    fn a_strategy_switch_expands_alongside_the_other_changed_fields() {
        let input = campaign_bidding("SEARCH", json!({ "manual_cpc": {} }));
        let mut report = strategy_switch("manual_cpc");
        report.diffs[1].action = Action::Update {
            live_id: "42".to_string(),
            changed_fields: vec![FieldChange::named("name"), FieldChange::named("manual_cpc")],
        };
        let op = campaign_update_op(&input, &report);
        assert_eq!(
            op["updateMask"],
            json!("name,manual_cpc.enhanced_cpc_enabled")
        );
    }

    /// The bid amount lives on the ad group, and for a CPV strategy it is
    /// `target_cpv_micros` — not `cpc_bid_micros`, which stays zero (issue #109).
    #[test]
    fn ad_group_target_cpv_bid_update_sends_the_matching_json_field() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "V", "advertising_channel_type": "DEMAND_GEN",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{
                "id": "m.g", "name": "AG", "campaign": "m.c",
                "cpc_bid_micros": 0, "target_cpv_micros": 60000
            }]
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.b".to_string(),
                    kind: "campaign_budget",
                    action: Action::NoOp { live_id: "41".to_string() },
                },
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                ResourceDiff {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    action: Action::Update {
                        live_id: "43".to_string(),
                        changed_fields: vec![FieldChange::named("target_cpv_micros")],
                    },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 2,
            create_count: 0,
            update_count: 1,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let op = ops
            .iter()
            .find_map(|op| op.get("adGroupOperation"))
            .expect("ad group update op");
        assert_eq!(op["updateMask"], json!("target_cpv_micros"));
        assert_eq!(op["update"]["targetCpvMicros"], json!("60000"));
        assert!(
            op["update"].get("cpcBidMicros").is_none(),
            "an unchanged bid field must stay out of the update body: {op}"
        );
    }

    #[test]
    fn frequency_caps_create_nests_the_key_and_defaults_the_level() {
        let input = campaign_with_caps(json!([
            {"event_type": "IMPRESSION", "time_unit": "DAY", "time_length": 1, "cap": 3},
            {"event_type": "VIDEO_VIEW", "time_unit": "WEEK", "time_length": 2, "cap": 1,
             "level": "AD_GROUP"}
        ]));
        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 2,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let campaign = ops
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .expect("campaign create op");
        assert_eq!(
            campaign["frequencyCaps"],
            json!([
                {"key": {"level": "CAMPAIGN", "eventType": "IMPRESSION",
                         "timeUnit": "DAY", "timeLength": 1}, "cap": 3},
                {"key": {"level": "AD_GROUP", "eventType": "VIDEO_VIEW",
                         "timeUnit": "WEEK", "timeLength": 2}, "cap": 1}
            ]),
            "create body: {campaign}"
        );
    }

    #[test]
    fn clearing_every_cap_sends_an_empty_list_under_the_whole_field_mask() {
        let input = campaign_with_caps(json!([]));
        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.b".to_string(),
                    kind: "campaign_budget",
                    action: Action::NoOp { live_id: "41".to_string() },
                },
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::Update {
                        live_id: "42".to_string(),
                        changed_fields: vec![FieldChange::named("frequency_caps")],
                    },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 0,
            update_count: 1,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let op = plan.body["mutateOperations"][0]["campaignOperation"].clone();
        assert_eq!(op["updateMask"], json!("frequency_caps"));
        assert_eq!(op["update"]["frequencyCaps"], json!([]));
    }

    fn grouped_audience_and_criterion() -> (ExportInput, DiffReport) {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "custom_audiences": [{
                "id": "m.seg", "name": "Solar researchers", "type": "SEARCH",
                "members": [{"keyword": "rooftop solar cost"}]
            }],
            "audiences": [{
                "id": "m.aud",
                "name": "Home battery shoppers",
                "description": "In-market plus income",
                "segments": [
                    {"user_interest": "customers/100/userInterests/80277"},
                    {"custom_audience": "m.seg"}
                ],
                "age_ranges": ["AGE_RANGE_35_44", "AGE_RANGE_65_UP", "AGE_RANGE_UNDETERMINED"],
                "genders": ["UNDETERMINED"],
                "income_ranges": ["INCOME_RANGE_90_UP"],
                "excluded_user_lists": ["customers/100/userLists/778899"]
            }],
            "ad_group_criteria": [{
                "id": "m.cr", "ad_group": "m.g",
                "audience": {"audience": "m.aud"}
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                create_diff("m.seg", "custom_audience"),
                create_diff("m.aud", "audience"),
                create_diff("m.cr", "ad_group_criterion"),
            ],
            noop_count: 1,
            create_count: 3,
            ..DiffReport::default()
        };
        (input, report)
    }

    #[test]
    fn a_grouped_audience_rides_the_unified_batch_ahead_of_the_criterion() {
        // Issue #169: unlike a custom audience, `AudienceOperation` *is* a
        // MutateOperation member, so the audience and the criterion attaching it
        // commit together and the reference resolves through a temp id.
        let (input, report) = grouped_audience_and_criterion();
        assert!(
            build_custom_audience_mutate(&input, &report, true).is_some(),
            "the declared custom audience still needs its own service call"
        );
        let mut created = HashMap::new();
        created.insert("m.seg".to_string(), "customers/100/customAudiences/777".to_string());
        let plan = expect_plan(super::build_mutate_with_diff(&input, &report, true, &created));
        let ops = plan.body["mutateOperations"].as_array().expect("ops").clone();

        let audience_at = ops
            .iter()
            .position(|op| op.get("audienceOperation").is_some())
            .expect("audienceOperation in the batch");
        let criterion_at = ops
            .iter()
            .position(|op| op.get("adGroupCriterionOperation").is_some())
            .expect("adGroupCriterionOperation in the batch");
        assert!(audience_at < criterion_at, "audience must be created first");

        let create = &ops[audience_at]["audienceOperation"]["create"];
        assert_eq!(create["resourceName"], json!("customers/100/audiences/-1"));
        assert_eq!(create["name"], json!("Home battery shoppers"));
        assert_eq!(
            create["dimensions"][0]["audienceSegments"]["segments"],
            json!([
                {"userInterest": {"userInterestCategory": "customers/100/userInterests/80277"}},
                {"customAudience": {"customAudience": "customers/100/customAudiences/777"}}
            ])
        );
        // `AGE_RANGE_65_UP` is open-ended, `AGE_RANGE_UNDETERMINED` is the flag.
        assert_eq!(
            create["dimensions"][1]["age"],
            json!({
                "ageRanges": [{"minAge": 35, "maxAge": 44}, {"minAge": 65}],
                "includeUndetermined": true
            })
        );
        // A gender list of nothing but UNDETERMINED is the flag alone.
        assert_eq!(
            create["dimensions"][2]["gender"],
            json!({"includeUndetermined": true})
        );
        assert_eq!(
            create["dimensions"][3]["householdIncome"],
            json!({"incomeRanges": ["INCOME_RANGE_90_UP"]})
        );
        assert_eq!(
            create["exclusionDimension"],
            json!({"exclusions": [{"userList": {"userList": "customers/100/userLists/778899"}}]})
        );

        assert_eq!(
            ops[criterion_at]["adGroupCriterionOperation"]["create"]["audience"],
            json!({"audience": "customers/100/audiences/-1"})
        );
        assert!(plan.deferred.is_empty(), "no cross-call dependency to defer");
    }

    #[test]
    fn an_audience_waiting_on_a_new_custom_audience_defers_with_its_criterion() {
        // `validateOnly` gets no resource name back from
        // `CustomAudienceService`, so an audience holding that segment cannot be
        // named either — and neither can the criterion targeting it. Both defer
        // rather than sinking the batch with a resource-not-found.
        let (input, report) = grouped_audience_and_criterion();
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        assert_eq!(plan.deferred, vec!["m.aud".to_string(), "m.cr".to_string()]);
        let ops = plan.body["mutateOperations"].as_array().expect("ops");
        assert!(
            ops.iter().all(|op| op.get("audienceOperation").is_none()),
            "{ops:?}"
        );
    }

    #[test]
    fn editing_an_audience_masks_the_dimension_it_changed() {
        let (input, _) = grouped_audience_and_criterion();
        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                ResourceDiff {
                    address: "m.seg".to_string(),
                    kind: "custom_audience",
                    action: Action::NoOp { live_id: "777".to_string() },
                },
                ResourceDiff {
                    address: "m.cr".to_string(),
                    kind: "ad_group_criterion",
                    action: Action::NoOp { live_id: "3009~5009".to_string() },
                },
                ResourceDiff {
                    address: "m.aud".to_string(),
                    kind: "audience",
                    action: Action::Update {
                        live_id: "7001".to_string(),
                        changed_fields: vec![
                            FieldChange::named("segments"),
                            FieldChange::named("age_ranges"),
                            FieldChange::named("excluded_user_lists"),
                        ],
                    },
                },
            ],
            noop_count: 3,
            update_count: 1,
            ..DiffReport::default()
        };
        let mut created = HashMap::new();
        created.insert("m.seg".to_string(), "customers/100/customAudiences/777".to_string());
        let plan = expect_plan(super::build_mutate_with_diff(&input, &report, true, &created));
        let op = &plan.body["mutateOperations"][0]["audienceOperation"];
        // Every dimension is one repeated field, so the mask names the two paths
        // an audience has rather than the bidsmith attribute that moved.
        assert_eq!(op["updateMask"], json!("dimensions,exclusion_dimension"));
        assert_eq!(
            op["update"]["resourceName"],
            json!("customers/100/audiences/7001")
        );
    }

    #[test]
    fn a_new_ad_group_carries_the_grouped_audience_setting() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "ad_groups": [{
                "id": "m.g", "name": "Home battery", "campaign": "m.c",
                "audience_setting": {"use_audience_grouped": true}
            }]
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                create_diff("m.g", "ad_group"),
            ],
            noop_count: 1,
            create_count: 1,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        assert_eq!(
            plan.body["mutateOperations"][0]["adGroupOperation"]["create"]["audienceSetting"],
            json!({"useAudienceGrouped": true})
        );
    }

    fn segment_and_criterion() -> (ExportInput, DiffReport) {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "custom_audiences": [{
                "id": "m.seg", "name": "Ad blocker searchers", "type": "SEARCH",
                "description": "Search-intent segment",
                "members": [{"keyword": "ad blocker"}, {"url": "https://example.com/privacy"}]
            }],
            "campaign_criteria": [{
                "id": "m.cr", "campaign": "m.c",
                "audience": {"custom_audience": "m.seg"}
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                create_diff("m.seg", "custom_audience"),
                create_diff("m.cr", "campaign_criterion"),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 2,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        (input, report)
    }

    #[test]
    fn a_new_segment_goes_to_its_own_service_not_the_unified_batch() {
        // Issue #105: `MutateOperation` has no `custom_audience_operation`, so
        // one in the batch takes the whole atomic request down at parse time.
        let (input, report) = segment_and_criterion();
        let pass = build_custom_audience_mutate(&input, &report, true).expect("pre-batch call");
        assert_eq!(pass.endpoint, "customAudiences:mutate");
        assert_eq!(pass.operations.len(), 1);
        assert_eq!(pass.operations[0].address, "m.seg");

        let seg = &pass.body["operations"][0]["create"];
        assert_eq!(seg["type"], json!("SEARCH"));
        assert!(
            seg.get("resourceName").is_none(),
            "CustomAudienceService has no temp ids to claim: {seg}"
        );
        assert_eq!(
            seg["members"],
            json!([
                {"memberType": "KEYWORD", "keyword": "ad blocker"},
                {"memberType": "URL", "url": "https://example.com/privacy"}
            ]),
            "segment body: {seg}"
        );

        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        assert!(
            ops.iter().all(|op| op.get("customAudienceOperation").is_none()),
            "{ops:#?}"
        );
    }

    #[test]
    fn a_criterion_targets_the_segment_the_first_call_created() {
        let (input, report) = segment_and_criterion();
        let created = HashMap::from([(
            "m.seg".to_string(),
            "customers/100/customAudiences/777".to_string(),
        )]);
        let plan =
            expect_plan(super::build_mutate_with_diff(&input, &report, false, &created));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let cr = ops
            .iter()
            .find_map(|op| op.get("campaignCriterionOperation").and_then(|o| o.get("create")))
            .expect("criterion op");
        assert_eq!(
            cr["customAudience"]["customAudience"],
            json!("customers/100/customAudiences/777")
        );
        assert!(plan.deferred.is_empty(), "{:?}", plan.deferred);
    }

    #[test]
    fn a_criterion_waits_when_its_segment_has_no_resource_name_yet() {
        // The validateOnly pre-flight: CustomAudienceService returns errors but
        // no results, so there is nothing for the criterion to point at.
        let (input, report) = segment_and_criterion();
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        assert_eq!(plan.deferred, vec!["m.cr".to_string()]);
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        assert!(
            ops.iter().all(|op| op.get("campaignCriterionOperation").is_none()),
            "a criterion with an unresolvable audience must not sink the batch: {ops:#?}"
        );
    }

    #[test]
    fn placement_and_demographic_criteria_nest_under_their_api_message() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_criteria": [
                {"id": "m.ch", "campaign": "m.c", "youtube_channel": {"channel_id": "UCabc"}},
                {"id": "m.vid", "campaign": "m.c", "youtube_video": {"video_id": "dQw4w9WgXcQ"}},
                {"id": "m.top", "campaign": "m.c", "topic": {"topic_constant": "topicConstants/278"}},
                {"id": "m.int", "campaign": "m.c",
                 "user_interest": {"user_interest_category": "customers/100/userInterests/80546"}},
                {"id": "m.age", "campaign": "m.c", "negative": true,
                 "age_range": {"type": "AGE_RANGE_18_24"}},
                {"id": "m.list", "campaign": "m.c",
                 "audience": {"user_list": "customers/100/userLists/987"}}
            ]
        }))
        .expect("valid ExportInput");

        let mut diffs = vec![ResourceDiff {
            address: "m.c".to_string(),
            kind: "campaign",
            action: Action::NoOp { live_id: "42".to_string() },
        }];
        for id in ["m.ch", "m.vid", "m.top", "m.int", "m.age", "m.list"] {
            diffs.push(create_diff(id, "campaign_criterion"));
        }
        let report = DiffReport {
            diffs,
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 6,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let creates: Vec<&Value> = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|op| op.get("campaignCriterionOperation")?.get("create"))
            .collect();
        assert_eq!(creates.len(), 6);
        assert_eq!(creates[0]["youtubeChannel"], json!({"channelId": "UCabc"}));
        assert_eq!(creates[1]["youtubeVideo"], json!({"videoId": "dQw4w9WgXcQ"}));
        assert_eq!(creates[2]["topic"], json!({"topicConstant": "topicConstants/278"}));
        assert_eq!(
            creates[3]["userInterest"],
            json!({"userInterestCategory": "customers/100/userInterests/80546"})
        );
        assert_eq!(creates[4]["ageRange"], json!({"type": "AGE_RANGE_18_24"}));
        assert_eq!(creates[4]["negative"], json!(true));
        assert_eq!(
            creates[5]["userList"],
            json!({"userList": "customers/100/userLists/987"})
        );
    }

    #[test]
    fn an_ad_group_criterion_carries_every_targeting_axis_it_declares() {
        // Issue #110: cohort narrowing belongs on the ad group for video, so the
        // ad-group service has to accept the same criterion messages the
        // campaign one does.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "ad_group_criteria": [
                {"id": "m.aud", "ad_group": "m.ag",
                 "audience": {"user_list": "customers/100/userLists/987"}},
                {"id": "m.age", "ad_group": "m.ag", "bid_modifier": 1.2,
                 "age_range": {"type": "AGE_RANGE_35_44"}},
                {"id": "m.place", "ad_group": "m.ag", "negative": true,
                 "placement": {"url": "https://example.com/x"}},
                {"id": "m.geo", "ad_group": "m.ag",
                 "location": {"geo_target_constant": "geoTargetConstants/2702"}},
                {"id": "m.income", "ad_group": "m.ag",
                 "income_range": {"type": "INCOME_RANGE_90_UP"}},
                {"id": "m.parent", "ad_group": "m.ag",
                 "parental_status": {"type": "NOT_A_PARENT"}}
            ]
        }))
        .expect("valid ExportInput");

        let mut diffs = vec![ResourceDiff {
            address: "m.ag".to_string(),
            kind: "ad_group",
            action: Action::NoOp { live_id: "42".to_string() },
        }];
        for id in ["m.aud", "m.age", "m.place", "m.geo", "m.income", "m.parent"] {
            diffs.push(create_diff(id, "ad_group_criterion"));
        }
        let report = DiffReport {
            diffs,
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 6,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let creates: Vec<&Value> = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|op| op.get("adGroupCriterionOperation")?.get("create"))
            .collect();
        assert_eq!(creates.len(), 6);
        assert_eq!(
            creates[0]["userList"],
            json!({"userList": "customers/100/userLists/987"})
        );
        assert_eq!(creates[1]["ageRange"], json!({"type": "AGE_RANGE_35_44"}));
        assert_eq!(creates[1]["bidModifier"], json!(1.2));
        assert_eq!(creates[2]["placement"], json!({"url": "https://example.com/x"}));
        assert_eq!(creates[2]["negative"], json!(true));
        assert_eq!(
            creates[3]["location"],
            json!({"geoTargetConstant": "geoTargetConstants/2702"})
        );
        assert_eq!(creates[4]["incomeRange"], json!({"type": "INCOME_RANGE_90_UP"}));
        assert_eq!(creates[5]["parentalStatus"], json!({"type": "NOT_A_PARENT"}));
        // Issue #168: a constant-backed criterion's composite id must be the
        // constant's own, so no create may pin a temp resource name.
        for create in &creates {
            assert!(
                create.get("resourceName").is_none(),
                "criterion create must not pin a resource name: {create}"
            );
        }
    }

    #[test]
    fn an_ad_group_criterion_waits_for_the_segment_it_targets() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "custom_audiences": [{
                "id": "m.seg", "name": "Ad blocker searchers", "type": "SEARCH",
                "members": [{"keyword": "ad blocker"}]
            }],
            "ad_group_criteria": [{
                "id": "m.cr", "ad_group": "m.ag",
                "audience": {"custom_audience": "m.seg"}
            }]
        }))
        .expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.ag".to_string(),
                    kind: "ad_group",
                    action: Action::NoOp { live_id: "42".to_string() },
                },
                create_diff("m.seg", "custom_audience"),
                create_diff("m.cr", "ad_group_criterion"),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 2,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        assert_eq!(plan.deferred, vec!["m.cr".to_string()]);
        assert!(
            plan.body["mutateOperations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|op| op.get("adGroupCriterionOperation").is_none()),
            "a criterion with an unresolvable audience must not sink the batch"
        );

        let created = HashMap::from([(
            "m.seg".to_string(),
            "customers/100/customAudiences/777".to_string(),
        )]);
        let plan = expect_plan(super::build_mutate_with_diff(&input, &report, false, &created));
        let cr = plan.body["mutateOperations"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|op| op.get("adGroupCriterionOperation")?.get("create"))
            .expect("criterion op");
        assert_eq!(
            cr["customAudience"]["customAudience"],
            json!("customers/100/customAudiences/777")
        );
    }

    /// The only writable thing about a link Google attached is its status, and
    /// that is all the pause row asks for — no remove, and nothing that would
    /// need the link to be declared anywhere.
    #[test]
    fn a_pause_row_writes_only_the_link_status() {
        let input: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid ExportInput");
        let report = DiffReport {
            diffs: vec![ResourceDiff {
                address: "m.c (paused sitelink \"Also on Firefox\")".to_string(),
                kind: "campaign_asset",
                action: Action::Pause { live_id: "2~901~SITELINK".to_string() },
            }],
            pause_count: 1,
            ..DiffReport::default()
        };

        let Ok(plan) = build_mutate_with_diff(&input, &report, true) else {
            panic!("plan should build");
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        assert_eq!(ops.len(), 1, "{ops:?}");
        assert_eq!(
            ops[0]["campaignAssetOperation"],
            json!({
                "update": {
                    "resourceName": "customers/100/campaignAssets/2~901~SITELINK",
                    "status": "PAUSED",
                },
                "updateMask": "status",
            })
        );
    }

    #[test]
    fn destroys_are_ordered_before_creates() {
        // Issue #74: replacing an RSA in an ad group already at the 3-enabled cap
        // is a destroy of the old body + a create of the new one. The API applies
        // an atomic mutate's ops in array order and checks the per-ad-group
        // enabled cap against the running state, so the remove must precede the
        // create or the batch transiently hits 5 enabled and the whole thing is
        // rejected.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "ad_group_ads": [{
                "id": "m.new_ad",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://example.com"],
                    "responsive_search_ad": {
                        "headlines": [{"text": "Fresh copy"}],
                        "descriptions": [{"text": "Brand new."}]
                    }
                }
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.ag".to_string(),
                    kind: "ad_group",
                    action: Action::NoOp { live_id: "300".to_string() },
                },
                create_diff("m.new_ad", "ad_group_ad"),
                ResourceDiff {
                    address: "old ad (managed, no longer declared)".to_string(),
                    kind: "ad_group_ad",
                    action: Action::Delete { live_id: "900".to_string() },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 1,
            update_count: 0,
            delete_count: 1,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let remove_idx = ops
            .iter()
            .position(|o| o.get("adGroupAdOperation").and_then(|x| x.get("remove")).is_some())
            .expect("a remove op");
        let create_idx = ops
            .iter()
            .position(|o| o.get("adGroupAdOperation").and_then(|x| x.get("create")).is_some())
            .expect("a create op");
        assert!(
            remove_idx < create_idx,
            "destroy must precede create: remove at {remove_idx}, create at {create_idx}"
        );

        // operations[] stays index-aligned with mutateOperations[] so the plan can
        // attribute a per-op error back to its address via op_index.
        assert_eq!(plan.operations.len(), ops.len());
        assert_eq!(plan.operations[create_idx].address, "m.new_ad");
    }

    #[test]
    fn label_plan_emits_create_label_and_association() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaigns": [{
                "id": "m.c",
                "name": "C",
                "advertising_channel_type": "SEARCH",
                "campaign_budget": "customers/100/campaignBudgets/999"
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![ResourceDiff {
                address: "m.c".to_string(),
                kind: "campaign",
                action: Action::NoOp { live_id: "555".to_string() },
            }],
            label_plans: vec![LabelPlanEntry {
                address: "m.c".to_string(),
                kind: "campaign",
                label_address: "m.c".to_string(),
                existing_label_rn: None,
                stale_assoc_rn: Some("customers/100/campaignLabels/555~111".to_string()),
            }],
            claim_plans: Vec::new(),
            noop_count: 1,
            create_count: 0,
            update_count: 0,
            delete_count: 0,
            adopt_count: 1,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let label = ops
            .iter()
            .find_map(|o| o.get("labelOperation").and_then(|x| x.get("create")))
            .expect("a label create op");
        assert_eq!(label["name"].as_str().unwrap(), "bidsmith:address=m.c");
        let label_rn = label["resourceName"].as_str().unwrap();
        assert!(label_rn.contains("/labels/-"), "new label gets a temp id");

        let assoc = ops
            .iter()
            .find_map(|o| o.get("campaignLabelOperation").and_then(|x| x.get("create")))
            .expect("a campaign label association create");
        assert_eq!(assoc["campaign"].as_str().unwrap(), "customers/100/campaigns/555");
        assert_eq!(assoc["label"].as_str().unwrap(), label_rn);

        let removed = ops
            .iter()
            .find_map(|o| o.get("campaignLabelOperation").and_then(|x| x.get("remove")))
            .expect("the stale association is removed");
        assert_eq!(removed.as_str().unwrap(), "customers/100/campaignLabels/555~111");
    }

    #[test]
    fn delete_diff_emits_a_remove_op() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "ag (removed negative_keyword \"cheap\" BROAD)".to_string(),
                    kind: "ad_group_criterion",
                    action: Action::Delete { live_id: "3~101".to_string() },
                },
                ResourceDiff {
                    address: "set (removed negative_keyword \"globex\" BROAD)".to_string(),
                    kind: "shared_criterion",
                    action: Action::Delete { live_id: "50~201".to_string() },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 0,
            update_count: 0,
            delete_count: 2,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        assert_eq!(ops.len(), 2, "expected two remove ops, got {ops:?}");

        let agc = ops
            .iter()
            .find_map(|op| op.get("adGroupCriterionOperation").and_then(|o| o.get("remove")))
            .expect("ad group criterion remove op");
        assert_eq!(
            agc.as_str().unwrap(),
            "customers/6571974784/adGroupCriteria/3~101"
        );

        let sc = ops
            .iter()
            .find_map(|op| op.get("sharedCriterionOperation").and_then(|o| o.get("remove")))
            .expect("shared criterion remove op");
        assert_eq!(
            sc.as_str().unwrap(),
            "customers/6571974784/sharedCriteria/50~201"
        );
    }

    #[test]
    fn pruned_asset_links_remove_before_the_parent_they_hang_off() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "c (managed, no longer declared)".to_string(),
                    kind: "campaign",
                    action: Action::Delete { live_id: "100".to_string() },
                },
                ResourceDiff {
                    address: "account (removed account-level callout \"Install Now!\")".to_string(),
                    kind: "customer_asset",
                    action: Action::Delete { live_id: "910~CALLOUT".to_string() },
                },
                ResourceDiff {
                    address: "c (removed sitelink \"Also on Firefox\")".to_string(),
                    kind: "campaign_asset",
                    action: Action::Delete { live_id: "100~901~SITELINK".to_string() },
                },
            ],
            delete_count: 3,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let envelopes: Vec<&str> = ops
            .iter()
            .filter_map(|o| o.as_object().and_then(|m| m.keys().next()).map(String::as_str))
            .collect();
        assert_eq!(
            envelopes,
            vec![
                "campaignAssetOperation",
                "customerAssetOperation",
                "campaignOperation"
            ],
            "a link has to be detached before its campaign goes: {ops:?}"
        );

        let link = ops
            .iter()
            .find_map(|o| o.get("campaignAssetOperation").and_then(|x| x.get("remove")))
            .expect("campaign asset remove op");
        assert_eq!(
            link.as_str().unwrap(),
            "customers/6571974784/campaignAssets/100~901~SITELINK"
        );
        let account = ops
            .iter()
            .find_map(|o| o.get("customerAssetOperation").and_then(|x| x.get("remove")))
            .expect("customer asset remove op");
        assert_eq!(
            account.as_str().unwrap(),
            "customers/6571974784/customerAssets/910~CALLOUT"
        );
    }

    #[test]
    fn new_shared_set_members_create_without_id() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
            "shared_sets": [{
                "id": "account.google_ads_shared_set.platform_negative_keywords",
                "name": "platform campaigns negative keywords",
                "type": "NEGATIVE_KEYWORDS",
                "status": "ENABLED"
            }],
            "shared_criteria": [{
                "id": "account.google_ads_shared_set.platform_negative_keywords~0",
                "shared_set": "account.google_ads_shared_set.platform_negative_keywords",
                "keyword": { "text": "ad blocker detector", "match_type": "PHRASE" }
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                create_diff(
                    "account.google_ads_shared_set.platform_negative_keywords",
                    "shared_set",
                ),
                create_diff(
                    "account.google_ads_shared_set.platform_negative_keywords~0",
                    "shared_criterion",
                ),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 2,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let set_create = ops
            .iter()
            .find_map(|op| op.get("sharedSetOperation").and_then(|o| o.get("create")))
            .expect("shared set create op");
        let set_rn = set_create["resourceName"].as_str().unwrap();
        assert!(
            set_rn.contains("/sharedSets/-"),
            "new set should get a temp negative resource name, got {set_rn}"
        );

        let crit_create = ops
            .iter()
            .find_map(|op| {
                op.get("sharedCriterionOperation")
                    .and_then(|o| o.get("create"))
            })
            .expect("shared criterion create op");

        assert!(
            crit_create.get("resourceName").is_none(),
            "shared criterion create must not pin an id/resource_name"
        );
        assert_eq!(
            crit_create["sharedSet"].as_str().unwrap(),
            set_rn,
            "member must reference the parent set's temp resource name"
        );
    }

    #[test]
    fn new_campaign_criteria_do_not_reclaim_the_campaign_temp_id() {
        // Green-field US/English campaign: location/language criteria have no own negative id, so a pinned composite resource_name re-claimed the new campaign's temp id (-2) and the API rejected the whole batch.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
            "campaign_budgets": [{"id": "m.b", "name": "B", "amount_micros": 15000000}],
            "campaigns": [{
                "id": "m.c", "name": "HBO", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b"
            }],
            "campaign_criteria": [
                {"id": "m.loc", "campaign": "m.c", "location": {"geo_target_constant": "geoTargetConstants/2840"}},
                {"id": "m.lang", "campaign": "m.c", "language": {"language_constant": "languageConstants/1000"}},
                {"id": "m.neg", "campaign": "m.c", "negative": true, "keyword": {"text": "free", "match_type": "BROAD"}}
            ]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
                create_diff("m.loc", "campaign_criterion"),
                create_diff("m.lang", "campaign_criterion"),
                create_diff("m.neg", "campaign_criterion"),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 5,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let campaign_rn = ops
            .iter()
            .find_map(|op| op.get("campaignOperation").and_then(|o| o.get("create")))
            .and_then(|c| c.get("resourceName"))
            .and_then(Value::as_str)
            .expect("campaign create op");
        assert_eq!(campaign_rn, "customers/6571974784/campaigns/-2");

        let criteria: Vec<&Value> = ops
            .iter()
            .filter_map(|op| {
                op.get("campaignCriterionOperation").and_then(|o| o.get("create"))
            })
            .collect();
        assert_eq!(criteria.len(), 3, "every declared criterion emits a create op");

        for create in &criteria {
            assert!(
                create.get("resourceName").is_none(),
                "criterion create must not pin a resource_name that re-claims the campaign temp id: {create}"
            );
            assert_eq!(
                create["campaign"].as_str().unwrap(),
                campaign_rn,
                "the criterion references the campaign by its temp resource name"
            );
        }

        // The campaign temp id (-2) is claimed exactly once across the batch: by
        // the campaign op itself. No other op pins it in its own id.
        let claims = ops
            .iter()
            .filter_map(|op| op.as_object())
            .flat_map(|m| m.values())
            .filter_map(|o| o.get("create"))
            .filter_map(|c| c.get("resourceName").and_then(Value::as_str))
            .filter(|rn| rn.split('/').next_back() == Some("-2"))
            .count();
        assert_eq!(claims, 1, "only the campaign claims temp id -2");
    }

    #[test]
    fn new_labels_do_not_reclaim_resource_temp_ids() {
        // Issue #70: creating a budget + campaign together was rejected with
        // "Creating more than one resource with the same temp ID is not allowed".
        // The label counter restarted at -1, colliding with the budget's temp id
        // -1. Temp ids are unique per request across *all* resource types, so the
        // campaign's new bidsmith:address label must not reclaim -1.
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
            "campaign_budgets": [{"id": "m.b", "name": "GH_Cookies", "amount_micros": 10000000}],
            "campaigns": [{
                "id": "m.c", "name": "GH_Cookies", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b", "manual_cpc": {"enhanced_cpc_enabled": false}
            }]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                create_diff("m.b", "campaign_budget"),
                create_diff("m.c", "campaign"),
            ],
            label_plans: vec![LabelPlanEntry {
                address: "m.c".to_string(),
                kind: "campaign",
                label_address: "m.c".to_string(),
                existing_label_rn: None,
                stale_assoc_rn: None,
            }],
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 2,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        // Every resourceName a create pins is a temp-id claim. Collect the
        // trailing negative id of each and assert the whole request has no
        // duplicates — the exact invariant the API enforces.
        let temp_ids: Vec<i64> = ops
            .iter()
            .filter_map(|op| op.as_object())
            .flat_map(|m| m.values())
            .filter_map(|o| o.get("create"))
            .filter_map(|c| c.get("resourceName").and_then(Value::as_str))
            .filter_map(|rn| rn.rsplit('/').next())
            .filter_map(|id| id.parse::<i64>().ok())
            .filter(|id| *id < 0)
            .collect();

        let unique: HashSet<i64> = temp_ids.iter().copied().collect();
        assert_eq!(
            temp_ids.len(),
            unique.len(),
            "temp ids must be unique across the whole batch, got {temp_ids:?}"
        );

        let label_rn = ops
            .iter()
            .find_map(|o| o.get("labelOperation").and_then(|x| x.get("create")))
            .and_then(|c| c.get("resourceName"))
            .and_then(Value::as_str)
            .expect("a label create op");
        assert_eq!(
            label_rn, "customers/6571974784/labels/-3",
            "the new label continues the shared counter past the two resource creates"
        );
    }

    #[test]
    fn new_shared_set_attachments_share_one_temp_id() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "6571974784",
            "shared_sets": [{
                "id": "account.google_ads_shared_set.platform_negative_keywords",
                "name": "platform campaigns negative keywords",
                "type": "NEGATIVE_KEYWORDS",
                "status": "ENABLED"
            }],
            "campaign_shared_sets": [
                {
                    "id": "chrome.google_ads_campaign_shared_set.platform_negatives",
                    "campaign": "customers/6571974784/campaigns/111",
                    "shared_set": "account.google_ads_shared_set.platform_negative_keywords"
                },
                {
                    "id": "firefox.google_ads_campaign_shared_set.platform_negatives",
                    "campaign": "customers/6571974784/campaigns/222",
                    "shared_set": "account.google_ads_shared_set.platform_negative_keywords"
                }
            ]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                create_diff(
                    "account.google_ads_shared_set.platform_negative_keywords",
                    "shared_set",
                ),
                create_diff(
                    "chrome.google_ads_campaign_shared_set.platform_negatives",
                    "campaign_shared_set",
                ),
                create_diff(
                    "firefox.google_ads_campaign_shared_set.platform_negatives",
                    "campaign_shared_set",
                ),
            ],
            label_plans: Vec::new(),
            claim_plans: Vec::new(),
            noop_count: 0,
            create_count: 3,
            update_count: 0,
            delete_count: 0,
            adopt_count: 0,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let set_create = ops
            .iter()
            .find_map(|op| op.get("sharedSetOperation").and_then(|o| o.get("create")))
            .expect("shared set create op");
        let set_rn = set_create["resourceName"].as_str().unwrap();
        assert!(
            set_rn.contains("/sharedSets/-"),
            "new set should get a temp negative resource name, got {set_rn}"
        );

        let attachments: Vec<&Value> = ops
            .iter()
            .filter_map(|op| {
                op.get("campaignSharedSetOperation")
                    .and_then(|o| o.get("create"))
            })
            .collect();
        assert_eq!(
            attachments.len(),
            2,
            "both attachments should emit a create op"
        );

        for create in attachments {
            assert!(
                create.get("resourceName").is_none(),
                "campaign shared set create must not pin a resource name that re-claims the new set's temp id"
            );
            assert_eq!(
                create["sharedSet"].as_str().unwrap(),
                set_rn,
                "every attachment must reference the one new set's temp resource name"
            );
        }
    }

    #[test]
    fn sitelink_asset_and_campaign_link_create_with_temp_id_wiring() {
        // A fresh sitelink asset + the campaign_asset that links it: the asset
        // create must precede the link create, and the link's `asset` field must
        // reference the asset op's temp resource name so the API resolves it.
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "sitelink_assets": [{
                "id": "m.add_to_chrome",
                "link_text": "Add to Chrome",
                "description1": "Free, open source",
                "final_urls": ["https://ghostery.com/get"]
            }],
            "campaign_assets": [{
                "id": "m.gh_sitelink",
                "campaign": "customers/100/campaigns/555",
                "asset": "m.add_to_chrome",
                "field_type": "SITELINK",
                "status": "ENABLED"
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "image_assets": [{ "id": "77", "name": "Square logo" }]
        }))
        .expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let plan = match build_mutate_with_diff(&declared, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let asset_idx = ops
            .iter()
            .position(|o| o.get("assetOperation").is_some())
            .expect("an asset create op");
        let link_idx = ops
            .iter()
            .position(|o| o.get("campaignAssetOperation").is_some())
            .expect("a campaign asset create op");
        assert!(
            asset_idx < link_idx,
            "the referenced asset must be created before the link that uses it"
        );

        let asset = ops[asset_idx]["assetOperation"]["create"].clone();
        let asset_rn = asset["resourceName"].as_str().unwrap();
        assert!(asset_rn.starts_with("customers/100/assets/-"), "temp asset id: {asset_rn}");
        assert_eq!(
            asset["sitelinkAsset"]["linkText"].as_str().unwrap(),
            "Add to Chrome"
        );
        assert_eq!(
            asset["finalUrls"][0].as_str().unwrap(),
            "https://ghostery.com/get"
        );

        let link = ops[link_idx]["campaignAssetOperation"]["create"].clone();
        assert!(
            link.get("resourceName").is_none(),
            "campaign asset create must not pin a composite id that re-claims the new asset's temp id"
        );
        assert_eq!(link["campaign"].as_str().unwrap(), "customers/100/campaigns/555");
        assert_eq!(
            link["asset"].as_str().unwrap(),
            asset_rn,
            "the link must reference the new asset's temp resource name"
        );
        assert_eq!(link["fieldType"].as_str().unwrap(), "SITELINK");
    }

    #[test]
    fn customer_asset_link_to_a_new_asset_is_created_without_a_resource_name() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "sitelink_assets": [{
                "id": "m.pricing",
                "link_text": "Pricing",
                "final_urls": ["https://example.com/pricing/"]
            }],
            "customer_assets": [{
                "id": "m.pricing_link",
                "asset": "m.pricing",
                "field_type": "SITELINK",
                "status": "ENABLED"
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let Ok(plan) = build_mutate_with_diff(&declared, &report, true) else {
            panic!("plan should build");
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let asset_rn = ops
            .iter()
            .find_map(|o| o.get("assetOperation")?.get("create")?.get("resourceName")?.as_str())
            .expect("an asset create op");
        let link = ops
            .iter()
            .find_map(|o| o.get("customerAssetOperation")?.get("create"))
            .expect("a customer asset create op");
        assert_eq!(
            link,
            &json!({ "asset": asset_rn, "fieldType": "SITELINK", "status": "ENABLED" })
        );
    }

    #[test]
    fn youtube_video_asset_and_video_ad_create_with_temp_id_wiring() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "DEMAND_GEN",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{
                "id": "m.brand_12s",
                "youtube_video_id": "dQw4w9WgXcQ",
                "youtube_video_title": "Brand 12s"
            }],
            "image_assets": [{ "id": "m.logo", "name": "Square logo" }],
            "ad_group_ads": [{
                "id": "m.preroll",
                "ad_group": "m.ag",
                "status": "PAUSED",
                "ad": {
                    "name": "Preroll 12s",
                    "final_urls": ["https://ghostery.com/get"],
                    "demand_gen_video_responsive_ad": {
                        "videos": ["m.brand_12s"],
                        "logo_images": ["m.logo"],
                        "business_name": "Ghostery",
                        "headlines": ["Block ads and trackers"],
                        "long_headlines": ["Ghostery blocks ads and trackers everywhere"],
                        "descriptions": ["Install the free extension"]
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "image_assets": [{ "id": "77", "name": "Square logo" }]
        }))
        .expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let plan = match build_mutate_with_diff(&declared, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let asset_idx = ops
            .iter()
            .position(|o| o.get("assetOperation").is_some())
            .expect("a youtube video asset create op");
        let ad_idx = ops
            .iter()
            .position(|o| o.get("adGroupAdOperation").is_some())
            .expect("an ad group ad create op");
        assert!(
            asset_idx < ad_idx,
            "the video asset must be created before the ad that references it"
        );

        let asset = ops[asset_idx]["assetOperation"]["create"].clone();
        let asset_rn = asset["resourceName"].as_str().unwrap();
        assert!(asset_rn.starts_with("customers/100/assets/-"), "temp asset id: {asset_rn}");
        assert_eq!(
            asset["youtubeVideoAsset"]["youtubeVideoId"].as_str().unwrap(),
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            asset["youtubeVideoAsset"]["youtubeVideoTitle"].as_str().unwrap(),
            "Brand 12s"
        );

        let ad =
            ops[ad_idx]["adGroupAdOperation"]["create"]["ad"]["demandGenVideoResponsiveAd"].clone();
        assert_eq!(
            ad["videos"][0]["asset"].as_str().unwrap(),
            asset_rn,
            "the creative must reference the new asset's temp resource name"
        );
        assert_eq!(ad["headlines"][0]["text"].as_str().unwrap(), "Block ads and trackers");
        assert_eq!(
            ad["longHeadlines"][0]["text"].as_str().unwrap(),
            "Ghostery blocks ads and trackers everywhere"
        );
        assert_eq!(ad["descriptions"][0]["text"].as_str().unwrap(), "Install the free extension");
    }

    #[test]
    fn video_asset_matching_live_is_reused_rather_than_recreated() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{ "id": "m.brand_12s", "youtube_video_id": "dQw4w9WgXcQ" }],
            "image_assets": [{ "id": "m.logo", "name": "Square logo" }],
            "ad_group_ads": [{
                "id": "m.preroll",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "demand_gen_video_responsive_ad": {
                        "videos": ["m.brand_12s"],
                        "logo_images": ["m.logo"],
                        "business_name": "Ghostery",
                        "headlines": ["Block ads"]
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "youtube_video_assets": [{ "id": "42", "youtube_video_id": "dQw4w9WgXcQ" }],
            "image_assets": [{ "id": "77", "name": "Square logo" }]
        }))
        .expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let plan = expect_plan(build_mutate_with_diff(&declared, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        assert!(
            !ops.iter().any(|o| o.get("assetOperation").is_some()),
            "an existing video asset must not be created again"
        );
        let ad = ops
            .iter()
            .find_map(|o| o.get("adGroupAdOperation").and_then(|o| o.get("create")))
            .expect("ad group ad create op");
        assert_eq!(
            ad["ad"]["demandGenVideoResponsiveAd"]["videos"][0]["asset"].as_str().unwrap(),
            "customers/100/assets/42",
            "the creative must point at the live asset"
        );
    }

    #[test]
    fn demand_gen_video_ad_needs_business_name_and_logo_images() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{ "id": "m.short", "youtube_video_id": "dQw4w9WgXcQ" }],
            "ad_group_ads": [{
                "id": "m.dg",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "demand_gen_video_responsive_ad": {
                        "videos": ["m.short"],
                        "headlines": ["Block ads"]
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let Err(errs) = build_mutate_with_diff(&declared, &report, true) else {
            panic!("an unbuildable demand gen ad should fail the plan");
        };
        let messages = errs
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(messages.contains("business_name"), "{messages}");
        assert!(messages.contains("logo_images"), "{messages}");
    }

    #[test]
    fn demand_gen_video_ad_creates_with_business_name() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{ "id": "m.short", "youtube_video_id": "dQw4w9WgXcQ" }],
            "image_assets": [{ "id": "m.logo", "name": "Square logo" }],
            "call_to_action_assets": [{ "id": "m.cta", "call_to_action": "SHOP_NOW" }],
            "ad_group_ads": [{
                "id": "m.dg",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "demand_gen_video_responsive_ad": {
                        "videos": ["m.short"],
                        "logo_images": ["m.logo"],
                        "call_to_actions": ["m.cta"],
                        "headlines": ["Block ads"],
                        "descriptions": ["Free and open source"],
                        "business_name": "Ghostery",
                        "breadcrumb1": "Privacy"
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "image_assets": [{ "id": "77", "name": "Square logo" }]
        }))
        .expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let plan = expect_plan(build_mutate_with_diff(&declared, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let dg = ops
            .iter()
            .find_map(|o| o.get("adGroupAdOperation").and_then(|o| o.get("create")))
            .expect("ad group ad create op")["ad"]["demandGenVideoResponsiveAd"]
            .clone();
        assert_eq!(dg["businessName"]["text"].as_str().unwrap(), "Ghostery");
        assert_eq!(dg["headlines"][0]["text"].as_str().unwrap(), "Block ads");
        assert_eq!(dg["breadcrumb1"].as_str().unwrap(), "Privacy");
        assert!(dg["videos"][0]["asset"].as_str().unwrap().starts_with("customers/100/assets/-"));
        assert_eq!(
            dg["logoImages"][0]["asset"].as_str().unwrap(),
            "customers/100/assets/77",
            "a logo image is referenced, never created"
        );
        assert!(
            dg["callToActions"][0]["asset"].as_str().unwrap().starts_with("customers/100/assets/-"),
            "the button asset is created in the same batch: {dg}"
        );
        let cta_idx = ops
            .iter()
            .position(|o| o.pointer("/assetOperation/create/callToActionAsset").is_some())
            .expect("a call to action asset create op");
        let ad_idx = ops
            .iter()
            .position(|o| o.get("adGroupAdOperation").is_some())
            .expect("an ad group ad create op");
        assert!(cta_idx < ad_idx, "the button must be created before the ad that references it");
    }

    #[test]
    fn a_video_ad_creative_cannot_be_created_and_the_error_names_adoption() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{ "id": "m.brand", "youtube_video_id": "dQw4w9WgXcQ" }],
            "ad_group_ads": [{
                "id": "m.preroll",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "video_ad": { "video": "m.brand" }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let Err(errs) = build_mutate_with_diff(&declared, &report, true) else {
            panic!("the VIDEO channel refuses this creative; the plan must say so");
        };
        let messages =
            errs.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n");
        assert!(messages.contains("video_ad"), "{messages}");
        assert!(messages.contains("adopt"), "the fix is the point: {messages}");
    }

    #[test]
    fn an_ads_display_url_and_mobile_urls_reach_the_wire() {
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Brand", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Brand", "advertising_channel_type": "SEARCH",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "Core", "campaign": "m.c" }],
            "ad_group_ads": [{
                "id": "m.rsa",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "final_mobile_urls": ["https://m.ghostery.com/get"],
                    "display_url": "www.ghostery.com",
                    "responsive_search_ad": {
                        "headlines": [{ "text": "Block ads" }],
                        "descriptions": [{ "text": "Free and open source" }]
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let plan = expect_plan(build_mutate_with_diff(&declared, &report, true));
        let ops = plan.body["mutateOperations"].as_array().unwrap();
        let ad = ops
            .iter()
            .find_map(|o| o.get("adGroupAdOperation").and_then(|o| o.get("create")))
            .expect("ad group ad create op")["ad"]
            .clone();
        assert_eq!(ad["displayUrl"].as_str().unwrap(), "www.ghostery.com");
        assert_eq!(ad["finalMobileUrls"][0].as_str().unwrap(), "https://m.ghostery.com/get");
    }

    #[test]
    fn a_video_responsive_ad_creative_cannot_be_created_and_the_error_names_adoption() {
        // v24 made business name and logo images Required on this ad type and
        // the block models neither, so the create must fail the plan instead of
        // sinking the atomic batch at apply.
        let declared: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaign_budgets": [{ "id": "m.b", "name": "Preroll", "amount_micros": 10000000 }],
            "campaigns": [{
                "id": "m.c", "name": "Preroll", "advertising_channel_type": "VIDEO",
                "campaign_budget": "m.b"
            }],
            "ad_groups": [{ "id": "m.ag", "name": "In-stream", "campaign": "m.c" }],
            "youtube_video_assets": [{ "id": "m.brand", "youtube_video_id": "dQw4w9WgXcQ" }],
            "ad_group_ads": [{
                "id": "m.preroll",
                "ad_group": "m.ag",
                "ad": {
                    "final_urls": ["https://ghostery.com/get"],
                    "video_responsive_ad": {
                        "video": "m.brand",
                        "headlines": ["Block ads"],
                        "breadcrumb1": "AdBlocker",
                        "breadcrumb2": "Browser"
                    }
                }
            }]
        }))
        .expect("valid ExportInput");
        let live: ExportInput =
            serde_json::from_value(json!({ "customer_id": "100" })).expect("valid live");

        let report = crate::api::diff::diff(&declared, &live);
        let Err(errs) = build_mutate_with_diff(&declared, &report, true) else {
            panic!("a video_responsive_ad create should fail the plan");
        };
        let messages = errs
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(messages.contains("logo images"), "{messages}");
        assert!(messages.contains("adopt"), "{messages}");
    }

    #[test]
    fn claim_plans_share_one_owns_label_and_release_stale_associations() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "campaigns": [{
                "id": "m.c",
                "name": "C",
                "advertising_channel_type": "SEARCH",
                "campaign_budget": "customers/100/campaignBudgets/999"
            }],
            "ad_groups": [{"id": "m.g", "name": "G", "campaign": "m.c"}]
        }))
        .expect("valid ExportInput");

        let report = DiffReport {
            diffs: vec![
                ResourceDiff {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    action: Action::NoOp { live_id: "555".to_string() },
                },
                ResourceDiff {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    action: Action::NoOp { live_id: "300".to_string() },
                },
            ],
            label_plans: Vec::new(),
            claim_plans: vec![
                ClaimPlanEntry {
                    address: "m.c".to_string(),
                    kind: "campaign",
                    category: "keyword_negative",
                    existing_label_rn: None,
                    stale_assoc_rn: None,
                },
                ClaimPlanEntry {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    category: "keyword_negative",
                    existing_label_rn: None,
                    stale_assoc_rn: None,
                },
                ClaimPlanEntry {
                    address: "m.g".to_string(),
                    kind: "ad_group",
                    category: "location",
                    existing_label_rn: None,
                    stale_assoc_rn: Some("customers/100/adGroupLabels/300~779".to_string()),
                },
            ],
            noop_count: 2,
            create_count: 0,
            update_count: 0,
            delete_count: 0,
            adopt_count: 2,
            ..DiffReport::default()
        };

        let plan = match build_mutate_with_diff(&input, &report, true) {
            Ok(plan) => plan,
            Err(errs) => panic!(
                "plan should build: {}",
                errs.iter()
                    .map(|e| format!("{}: {}", e.address, e.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        let ops = plan.body["mutateOperations"].as_array().unwrap();

        let label_creates: Vec<&Value> = ops
            .iter()
            .filter_map(|o| o.get("labelOperation").and_then(|x| x.get("create")))
            .collect();
        assert_eq!(
            label_creates.len(),
            1,
            "two claims of the same category must mint one label: {ops:?}"
        );
        assert_eq!(
            label_creates[0]["name"].as_str().unwrap(),
            "bidsmith:owns=keyword_negative"
        );
        let label_rn = label_creates[0]["resourceName"].as_str().unwrap();

        let campaign_assoc = ops
            .iter()
            .find_map(|o| o.get("campaignLabelOperation").and_then(|x| x.get("create")))
            .expect("a campaign claim association");
        assert_eq!(
            campaign_assoc["campaign"].as_str().unwrap(),
            "customers/100/campaigns/555"
        );
        assert_eq!(campaign_assoc["label"].as_str().unwrap(), label_rn);

        let ag_assoc = ops
            .iter()
            .find_map(|o| o.get("adGroupLabelOperation").and_then(|x| x.get("create")))
            .expect("an ad group claim association");
        assert_eq!(ag_assoc["adGroup"].as_str().unwrap(), "customers/100/adGroups/300");
        assert_eq!(ag_assoc["label"].as_str().unwrap(), label_rn);

        let release = ops
            .iter()
            .find_map(|o| o.get("adGroupLabelOperation").and_then(|x| x.get("remove")))
            .expect("a claim release");
        assert_eq!(release.as_str().unwrap(), "customers/100/adGroupLabels/300~779");
    }

    #[test]
    fn a_conversion_action_create_carries_what_the_conversions_column_reports() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "conversion_actions": [{
                "id": "m.pageview",
                "name": "Imported event",
                "type": "GOOGLE_ANALYTICS_4_CUSTOM",
                "category": "PAGE_VIEW",
                "primary_for_goal": false,
                "include_in_conversions_metric": false,
                "phone_call_duration_seconds": 60,
                "attribution_model_settings": {
                    "attribution_model": "GOOGLE_SEARCH_ATTRIBUTION_DATA_DRIVEN"
                }
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![create_diff("m.pageview", "conversion_action")]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let create = &plan.body["mutateOperations"][0]["conversionActionOperation"]["create"];
        assert_eq!(create["primaryForGoal"], json!(false));
        assert_eq!(create["includeInConversionsMetric"], json!(false));
        // int64 rides as a string in the REST JSON, like the lookback windows.
        assert_eq!(create["phoneCallDurationSeconds"], json!("60"));
        assert_eq!(
            create["attributionModelSettings"]["attributionModel"],
            json!("GOOGLE_SEARCH_ATTRIBUTION_DATA_DRIVEN")
        );
    }

    #[test]
    fn demoting_a_conversion_action_updates_that_field_alone() {
        let input: ExportInput = serde_json::from_value(json!({
            "customer_id": "100",
            "conversion_actions": [{
                "id": "m.pageview",
                "name": "Imported event",
                "type": "GOOGLE_ANALYTICS_4_CUSTOM",
                "category": "PAGE_VIEW",
                "primary_for_goal": false
            }]
        }))
        .expect("valid ExportInput");
        let report = report_of(vec![update_diff(
            "m.pageview",
            "conversion_action",
            &["primary_for_goal"],
        )]);
        let plan = expect_plan(build_mutate_with_diff(&input, &report, true));
        let op = &plan.body["mutateOperations"][0]["conversionActionOperation"];
        assert_eq!(op["updateMask"], json!("primary_for_goal"));
        assert_eq!(op["update"]["primaryForGoal"], json!(false));
        assert_eq!(
            op["update"]["resourceName"],
            json!("customers/100/conversionActions/42")
        );
    }
}
