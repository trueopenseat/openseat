//! The variants of a document (stage 3d), as the API shows them. Variants
//! are declared in the project file only; the API lists them.

use super::schedules::ScheduleState;
use super::{Method, Route, Timestamp, path};
use crate::id::{RunId, SpaceName};
use crate::params::VariantName;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

/// `GET /spaces/{name}/variants`. `viewer`, scope `read`. Answers `200`
/// with the space's [`Variant`]s, by name; `[]` for a space without
/// variants, and for a service.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/variants");

pub fn variants_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

/// Where a variant is served under one of its space's addresses: `url`
/// is the address, with or without its final `/`.
pub fn variant_url(url: &str, variant: &VariantName) -> String {
    format!(
        "{}/.openseat/variants/{variant}/",
        url.trim_end_matches('/')
    )
}

/// A variant's own schedule, from the settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantSchedule {
    /// Five cron fields.
    pub schedule: String,
    /// The canonical IANA name.
    pub timezone: String,
    pub state: ScheduleState,
}

/// What a variant serves: the run that rendered it with the variant's
/// present values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantOutput {
    pub run_id: RunId,
    /// The number of the version that rendered it.
    pub version: u32,
    pub published_at: Timestamp,
}

/// One variant of a space. Its values are settings, shown to whoever may
/// read the space's settings (C16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    pub name: String,
    /// The complete values, given and defaulted, as of the active
    /// version's declarations.
    pub params: Map<String, Json>,
    /// `None` without a schedule of its own.
    pub schedule: Option<VariantSchedule>,
    /// Its address under the space's primary address.
    pub address: String,
    /// `None` until a run with the variant's present values has published.
    pub output: Option<VariantOutput>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::testing::*;
    use serde_json::json;

    #[test]
    fn a_variant_has_the_shape_of_the_specification() {
        let run = RunId::new();
        round_trip(
            &Variant {
                name: "apac".into(),
                params: json!({ "region": "APAC", "year": 2026 })
                    .as_object()
                    .cloned()
                    .unwrap(),
                schedule: Some(VariantSchedule {
                    schedule: "0 6 * * 1".into(),
                    timezone: "Asia/Singapore".into(),
                    state: ScheduleState::Active,
                }),
                address: "https://sales-report.apps.example.com/.openseat/variants/apac/".into(),
                output: Some(VariantOutput {
                    run_id: run,
                    version: 14,
                    published_at: ts("2026-11-30T22:00:04Z"),
                }),
            },
            json!({
                "name": "apac", "params": { "region": "APAC", "year": 2026 },
                "schedule": { "schedule": "0 6 * * 1", "timezone": "Asia/Singapore", "state": "active" },
                "address": "https://sales-report.apps.example.com/.openseat/variants/apac/",
                "output": { "run_id": run.to_string(), "version": 14,
                            "published_at": "2026-11-30T22:00:04.000Z" },
            }),
        );
        round_trip(
            &Variant {
                name: "emea".into(),
                params: Map::new(),
                schedule: None,
                address: "https://hub.example.com/s/report/.openseat/variants/emea/".into(),
                output: None,
            },
            json!({
                "name": "emea", "params": {}, "schedule": null,
                "address": "https://hub.example.com/s/report/.openseat/variants/emea/",
                "output": null,
            }),
        );
    }

    #[test]
    fn a_variants_address_is_under_the_spaces() {
        let apac = VariantName::parse("apac").unwrap();
        for url in [
            "https://report.apps.example.com/",
            "https://report.apps.example.com",
        ] {
            assert_eq!(
                variant_url(url, &apac),
                "https://report.apps.example.com/.openseat/variants/apac/"
            );
        }
        assert_eq!(
            variant_url("https://apps.example.com/s/report/", &apac),
            "https://apps.example.com/s/report/.openseat/variants/apac/"
        );
        assert_eq!(
            variants_path(&"report".parse().unwrap()),
            "/api/v1/spaces/report/variants"
        );
    }
}
