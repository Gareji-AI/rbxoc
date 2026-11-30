//! Creator configs: remote configuration and feature flags.
//!
//! `creator-configs-public-api` exposes a draft/publish workflow:
//!
//! 1. `GET .../repositories/{repository}` - read the values players see
//! 2. `PATCH .../draft` - edit the draft
//! 3. `PUT .../draft:overwrite` - replace the whole draft
//! 4. `POST .../publish` - promote the draft to live
//! 5. `GET .../revisions` - list history, with restore available
//!
//! Editing a draft never affects live values, so publish is the only step that
//! changes what the game reads. The commands keep that boundary visible.

use serde_json::{Value, json};

use crate::ctx::{Ctx, failure, failure_for_endpoint, path_segment};
use crate::output::{ErrorBody, Output};

/// Every value of the official `Repository` enum, which the `repository` path
/// parameter of each `creator-configs-public-api` operation uses.
/// `tests/fixtures/openapi-example-contract.json` records the same set.
pub const REPOSITORIES: &[&str] = &[
    "InExperienceConfig",
    "RecommendationServicesConfig",
    "DataStoresConfig",
    "ExtendedServicesConfig",
    "LeaderboardsConfig",
    "ExperienceUserConfig",
    "JourneysConfig",
    "AntiCheatConfig",
    "DataCaptureConfig",
];

const DRAFT_FIELDS: &[&str] = &["draftHash", "entries", "conditionalRules"];

pub fn validate_repository_name(repository: &str) -> Result<(), ErrorBody> {
    if REPOSITORIES.contains(&repository) {
        Ok(())
    } else {
        Err(ErrorBody {
            code: "invalid_repository",
            message: format!("--repository {repository} is not a public config repository"),
            status: None,
            detail: Some(format!("Use one of: {}", REPOSITORIES.join(", "))),
            refs: None,
        })
    }
}

pub fn validate_draft_document(document: &str) -> Result<Value, ErrorBody> {
    let body: Value = serde_json::from_str(document).map_err(|e| ErrorBody {
        code: "invalid_document",
        message: format!("--document is not valid JSON: {e}"),
        status: None,
        detail: Some("Example: --document '{\"entries\":{\"newShop\":true}}'".into()),
        refs: None,
    })?;
    let Some(object) = body.as_object() else {
        return Err(ErrorBody {
            code: "invalid_document",
            message: "--document must be a JSON object".into(),
            status: None,
            detail: Some("Example: --document '{\"entries\":{\"newShop\":true}}'".into()),
            refs: None,
        });
    };
    if let Some(key) = object
        .keys()
        .find(|key| !DRAFT_FIELDS.contains(&key.as_str()))
    {
        return Err(ErrorBody {
            code: "invalid_document",
            message: format!("--document field {key} is not in UpdateDraftRequest"),
            status: None,
            detail: Some(format!(
                "Allowed fields: {}. Example: {{\"entries\":{{\"newShop\":true}}}}",
                DRAFT_FIELDS.join(", ")
            )),
            refs: None,
        });
    }
    Ok(body)
}

fn entries_path(universe_id: u64, repository: &str) -> Result<String, ErrorBody> {
    let repository = path_segment(repository)?;
    Ok(format!(
        "/creator-configs-public-api/v1/configs/universes/{universe_id}/repositories/{repository}"
    ))
}

/// Read the live, published values.
pub async fn get(ctx: &Ctx, universe_id: u64, repository: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config get", err);
    }
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/full"),
        Err(err) => return failure("config get", err),
    };
    match ctx.get_json(&path).await {
        Ok(data) => Output::success(
            "config get",
            format!("Fetched published config for {repository}"),
            Some(data),
        ),
        Err(err) => failure_for_endpoint("config get", "config.get", err, &ctx.auth),
    }
}

/// Read the current draft.
pub async fn draft(ctx: &Ctx, universe_id: u64, repository: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config draft", err);
    }
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/draft"),
        Err(err) => return failure("config draft", err),
    };
    match ctx.get_json(&path).await {
        Ok(data) => Output::success(
            "config draft",
            format!("Fetched the draft for {repository}"),
            Some(data),
        ),
        Err(err) => failure_for_endpoint("config draft", "config.draft", err, &ctx.auth),
    }
}

/// Patch the draft with a JSON document.
pub async fn patch_draft(ctx: &Ctx, universe_id: u64, repository: &str, document: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config patch-draft", err);
    }
    let body = match validate_draft_document(document) {
        Ok(body) => body,
        Err(err) => return failure("config patch-draft", err),
    };
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/draft"),
        Err(err) => return failure("config patch-draft", err),
    };
    match ctx.send(ctx.client.patch(ctx.url(&path)).json(&body)).await {
        Ok(resp) => {
            finish_write(
                ctx,
                resp,
                "config patch-draft",
                "config.patch-draft",
                repository,
            )
            .await
        }
        Err(err) => {
            failure_for_endpoint("config patch-draft", "config.patch-draft", err, &ctx.auth)
        }
    }
}

/// Replace the whole draft.
pub async fn overwrite(ctx: &Ctx, universe_id: u64, repository: &str, document: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config overwrite", err);
    }
    let body = match validate_draft_document(document) {
        Ok(body) => body,
        Err(err) => return failure("config overwrite", err),
    };
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/draft:overwrite"),
        Err(err) => return failure("config overwrite", err),
    };
    match ctx.send(ctx.client.put(ctx.url(&path)).json(&body)).await {
        Ok(resp) => {
            finish_write(
                ctx,
                resp,
                "config overwrite",
                "config.overwrite",
                repository,
            )
            .await
        }
        Err(err) => failure_for_endpoint("config overwrite", "config.overwrite", err, &ctx.auth),
    }
}

/// Publish the draft so the game reads the new values.
/// `draft_hash` is the hash returned by a draft read or write.
pub async fn publish(
    ctx: &Ctx,
    universe_id: u64,
    repository: &str,
    draft_hash: Option<&str>,
    message: Option<&str>,
    deployment_strategy: Option<&str>,
) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config publish", err);
    }
    let Some(draft_hash) = draft_hash.filter(|hash| !hash.is_empty()) else {
        return failure(
            "config publish",
            ErrorBody {
                code: "draft_hash_required",
                message: "config publish requires the draft hash you reviewed".into(),
                status: None,
                detail: Some(
                    "Read it from `rbxoc config draft` or the draft write response, then pass --draft-hash. Optional fields are --message and --deployment-strategy Immediate|GradualRollout."
                        .into(),
                ),
                refs: None,
            },
        );
    };
    if let Some(strategy) = deployment_strategy
        && !matches!(strategy, "Immediate" | "GradualRollout")
    {
        return failure(
            "config publish",
            ErrorBody {
                code: "invalid_deployment_strategy",
                message: format!("--deployment-strategy {strategy} is not accepted"),
                status: None,
                detail: Some("Use Immediate or GradualRollout".into()),
                refs: None,
            },
        );
    }
    let mut body = json!({ "draftHash": draft_hash });
    if let Some(message) = message {
        body["message"] = json!(message);
    }
    if let Some(strategy) = deployment_strategy {
        body["deploymentStrategy"] = json!(strategy);
    }
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/publish"),
        Err(err) => return failure("config publish", err),
    };
    match ctx.send(ctx.client.post(ctx.url(&path)).json(&body)).await {
        Ok(resp) => {
            if !resp.status().is_success() {
                let err = crate::auth::error_from_response(resp).await;
                return failure_for_endpoint("config publish", "config.publish", err, &ctx.auth);
            }
            let data = match ctx.json_or_error(resp).await {
                Ok(data) => data,
                Err(err) => {
                    return failure_for_endpoint(
                        "config publish",
                        "config.publish",
                        err,
                        &ctx.auth,
                    );
                }
            };
            Output::success(
                "config publish",
                format!("Published the draft for {repository}"),
                Some(data),
            )
            .with_hints(vec![
                "The running game reads these values after it refreshes them".into(),
            ])
        }
        Err(err) => failure_for_endpoint("config publish", "config.publish", err, &ctx.auth),
    }
}

/// List revisions.
pub async fn revisions(ctx: &Ctx, universe_id: u64, repository: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config revisions", err);
    }
    let path = match entries_path(universe_id, repository) {
        Ok(base) => format!("{base}/revisions"),
        Err(err) => return failure("config revisions", err),
    };
    match ctx.get_json(&path).await {
        Ok(data) => {
            let count = data
                .get("revisions")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            Output::success(
                "config revisions",
                format!("Fetched {count} revisions for {repository}"),
                Some(data),
            )
        }
        Err(err) => failure_for_endpoint("config revisions", "config.revisions", err, &ctx.auth),
    }
}

/// Restore a previous revision into the draft.
pub async fn restore(ctx: &Ctx, universe_id: u64, repository: &str, revision_id: &str) -> Output {
    if let Err(err) = validate_repository_name(repository) {
        return failure("config restore", err);
    }
    let path = match entries_path(universe_id, repository).and_then(|base| {
        Ok(format!(
            "{base}/revisions/{}/restore",
            path_segment(revision_id)?
        ))
    }) {
        Ok(path) => path,
        Err(err) => return failure("config restore", err),
    };
    match ctx.send(ctx.client.post(ctx.url(&path))).await {
        Ok(resp) => {
            if !resp.status().is_success() {
                let err = crate::auth::error_from_response(resp).await;
                return failure_for_endpoint("config restore", "config.restore", err, &ctx.auth);
            }
            let data = match ctx.json_or_error(resp).await {
                Ok(data) => data,
                Err(err) => {
                    return failure_for_endpoint(
                        "config restore",
                        "config.restore",
                        err,
                        &ctx.auth,
                    );
                }
            };
            Output::success(
                "config restore",
                format!("Staged a revert to revision {revision_id}"),
                Some(data),
            )
            .with_hints(vec![
                "This stages the change. Run `rbxoc config publish` to make it live".into(),
            ])
        }
        Err(err) => failure_for_endpoint("config restore", "config.restore", err, &ctx.auth),
    }
}

/// Shared tail for draft writes.
async fn finish_write(
    ctx: &Ctx,
    resp: reqwest::Response,
    command: &str,
    endpoint_id: &str,
    repository: &str,
) -> Output {
    if !resp.status().is_success() {
        let err = crate::auth::error_from_response(resp).await;
        return failure_for_endpoint(command, endpoint_id, err, &ctx.auth);
    }
    let data = match ctx.json_or_error(resp).await {
        Ok(data) => data,
        Err(err) => return failure_for_endpoint(command, endpoint_id, err, &ctx.auth),
    };
    Output::success(
        command,
        format!("Updated the draft for {repository}"),
        Some(data),
    )
    .with_hints(vec![
        "Draft changes are not live until `rbxoc config publish --draft-hash <hash>` runs. Use the draftHash from this response.".into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_repositories_are_exactly_the_official_enum() {
        // #97: a repository the provider adds or removes must fail here, not
        // become a local `invalid_repository` for a served value.
        let excerpt: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/openapi-example-contract.json"
        ))
        .unwrap();
        let official: std::collections::BTreeSet<&str> = excerpt["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let accepted: std::collections::BTreeSet<&str> = REPOSITORIES.iter().copied().collect();
        assert_eq!(accepted, official);
        assert_eq!(REPOSITORIES.len(), accepted.len(), "duplicate repository");
        assert!(validate_repository_name("DataCaptureConfig").is_ok());
        for unknown in ["game", "datacaptureconfig", "DataCapture", ""] {
            assert_eq!(
                validate_repository_name(unknown).unwrap_err().code,
                "invalid_repository"
            );
        }
    }

    #[test]
    fn paths_are_universe_and_repository_scoped() {
        let base = entries_path(1, "game").unwrap();
        assert_eq!(
            base,
            "/creator-configs-public-api/v1/configs/universes/1/repositories/game"
        );
        assert!(format!("{base}/full").ends_with("/repositories/game/full"));
        assert!(format!("{base}/draft").ends_with("/repositories/game/draft"));
        assert!(format!("{base}/draft:overwrite").ends_with("/repositories/game/draft:overwrite"));
        assert!(format!("{base}/publish").ends_with("/repositories/game/publish"));
        assert!(format!("{base}/revisions").ends_with("/repositories/game/revisions"));
    }

    #[test]
    fn restore_path_includes_the_revision() {
        let path = format!("{}/revisions/r7/restore", entries_path(1, "game").unwrap());
        assert!(path.ends_with("/repositories/game/revisions/r7/restore"));
    }

    #[test]
    fn repository_is_one_encoded_segment() {
        assert!(
            entries_path(1, "a/b?c#d %")
                .unwrap()
                .ends_with("/a%2Fb%3Fc%23d%20%25")
        );
        assert!(entries_path(1, "..").is_err());
    }
}
