//! Calling `detect` and `plan` of an operator's definition in another
//! process.
//!
//! A definition is a program. Its text is bounded when it is loaded, but
//! what it builds when it is called is not: a function can nest a value
//! inside itself a hundred thousand times, and the evaluator, which walks
//! values on the stack of its thread, then ends the process it runs in.
//! The built-in definitions are part of the release and do no such thing.
//! An operator's definition is evaluated where its end is its own: the
//! Hub gives the registry an [`Outside`], and the registry sends every
//! call of an operator's `detect` or `plan` there.

use crate::engine::Limits;
use crate::registry::{DefinitionSource, Origin, Platform, Registry, SpaceInfo};
use openseat_types::plan::VersionPlan;
use openseat_types::ports::BundleFacts;
use openseat_types::project::RuntimeTable;
use openseat_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};

/// Which function of the definition is called, with what it is given
/// beside the bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
// A value of this type is made once per call and sent to a process.
#[allow(clippy::large_enum_variant)]
pub enum OutsideWork {
    Detect,
    Plan {
        runtime: RuntimeTable,
        space: SpaceInfo,
        platform: Platform,
    },
}

/// One call of an operator's definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutsideCall {
    /// The type's name, for what is said when there is no answer.
    pub content_type: String,
    pub file_name: String,
    /// The definition's text, as the Hub loaded it.
    pub source: String,
    pub work: OutsideWork,
}

/// What the call gave.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
// A value of this type is made once per call and read from a process.
#[allow(clippy::large_enum_variant)]
pub enum OutsideAnswer {
    /// The reason and the priority of a match, or that the type does not
    /// fit.
    Detect(Result<Option<(String, i32)>, Error>),
    /// The plan, and the unstable parts of the interface the call used.
    Plan(Result<(VersionPlan, Vec<String>), Error>),
}

/// Somewhere else to evaluate a definition: another process. `Err` says
/// that there is no answer, because the process could not be started or
/// was ended; the error is what the person whose deployment it was is
/// told.
pub trait Outside: Send + Sync {
    fn call(
        &self,
        call: &OutsideCall,
        facts: &dyn BundleFacts,
        limits: &Limits,
    ) -> Result<OutsideAnswer, Error>;

    /// Several calls about the same bundle, answered in their order: as
    /// many answers as calls. One process may answer them all, as long as
    /// a definition that ends it costs only its own answer.
    fn call_many(
        &self,
        calls: &[OutsideCall],
        facts: &dyn BundleFacts,
        limits: &Limits,
    ) -> Vec<Result<OutsideAnswer, Error>> {
        calls
            .iter()
            .map(|call| self.call(call, facts, limits))
            .collect()
    }
}

/// Answers a call, in the process that was started for it. The text is
/// loaded again, which is what the Hub did with it before, and the one
/// function is called with the same checks of what it returns.
pub fn answer(call: &OutsideCall, facts: &dyn BundleFacts, limits: &Limits) -> OutsideAnswer {
    let source = DefinitionSource::new(&call.file_name, &call.source).unverified();
    let definition = match Registry::evaluate(&source, Origin::Operator, limits) {
        Ok(definition) => definition,
        Err(error) => {
            return match call.work {
                OutsideWork::Detect => OutsideAnswer::Detect(Err(error)),
                OutsideWork::Plan { .. } => OutsideAnswer::Plan(Err(error)),
            };
        }
    };
    let name = definition.declaration.name.clone();
    let registry = Registry::of_one(definition, limits.clone());
    match &call.work {
        OutsideWork::Detect => {
            let mut detection = registry.detect_report(facts);
            OutsideAnswer::Detect(match detection.skipped.pop() {
                Some(skipped) => Err(skipped.error),
                None => Ok(detection.matches.pop().map(|m| (m.reason, m.priority))),
            })
        }
        OutsideWork::Plan {
            runtime,
            space,
            platform,
        } => OutsideAnswer::Plan(registry.plan_noting(&name, facts, runtime, space, platform)),
    }
}

/// The error for an answer of the wrong kind: a fault of the Hub.
pub(crate) fn mismatched() -> Error {
    Error::new(
        ErrorCode::PlanScriptError,
        "the process that evaluated the content type answered another question than the one \
         it was asked",
    )
}
