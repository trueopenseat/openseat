//! The values the Hub makes for a space and gives to its instances and runs
//! (EL-14): the `SECRET_KEY_BASE` of a release of Elixir.
//!
//! Such a value is none of the space's secrets. It is made when a spec first
//! needs it and never changes, on any node: visitors' sessions are signed
//! with it. A secret or a variable of its name is used in its place.

use crate::Deployer;
use crate::util::internal;
use openseat_secrets::{generated_value_binding, random_key_base};
use openseat_store::model::{GeneratedValue, Space};
use openseat_store::repo::Store;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::plan::{EnvironmentPlan, VersionPlan};
use std::collections::BTreeMap;

type Env = BTreeMap<String, String>;

/// What Phoenix signs and encrypts its sessions with.
const SECRET_KEY_BASE: &str = "SECRET_KEY_BASE";

/// The names of the values the Hub makes for an environment of this kind.
fn names_for(environment: &EnvironmentPlan) -> &'static [&'static str] {
    match environment {
        EnvironmentPlan::ElixirMix { .. } => &[SECRET_KEY_BASE],
        EnvironmentPlan::PythonUv { .. }
        | EnvironmentPlan::RRenv { .. }
        | EnvironmentPlan::RustCargo { .. }
        | EnvironmentPlan::PrebuiltBinary { .. } => &[],
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// The variables the Hub made for the space, for an instance or a run in
    /// this environment. Each is made when it is first asked for. The caller
    /// gives them as `generated` of [`crate::spec_builder::SpecInputs`] or
    /// [`crate::spec_builder::RunInputs`].
    ///
    /// `given` is what the instance or run gets under names of its own, and
    /// what wins over a value of the Hub's: the secrets, the space's plain
    /// variables and the plan's. A name in one of them is left out here, and
    /// its value is neither made nor opened. So a secret helps where the
    /// stored value does not open.
    ///
    /// Errors: `storage.database_unavailable` when the stored value does not
    /// open. No other one is made in its place, which would end every
    /// session without a word.
    pub async fn generated_env(
        &self,
        space: &Space,
        environment: &EnvironmentPlan,
        given: &[&Env],
    ) -> Result<Env> {
        let store = &self.inner.store;
        let mut env = Env::new();
        for name in names_for(environment) {
            if given.iter().any(|source| source.contains_key(*name)) {
                continue;
            }
            let mut stored = self.generated_value(space, name).await?;
            if stored.is_none() {
                let made = self.make_generated_value(space, name)?;
                store.insert_generated_value_if_absent(&made).await?;
                // Another node may have stored one first: what is stored
                // counts, not what was made here.
                stored = self.generated_value(space, name).await?;
            }
            let stored = stored.ok_or_else(|| {
                internal(format!("the value the Hub made for `{name}` is not stored"))
            })?;
            let value = self.open_generated_value(&stored)?;
            env.insert(
                (*name).to_owned(),
                String::from_utf8_lossy(&value).into_owned(),
            );
        }
        Ok(env)
    }

    /// Whether what is sealed for the space opens, as the end of a deployment
    /// of `plan` needs it: asked before the build, so that a lost key is not
    /// noticed only after it. Each value is wiped at once, and nothing is
    /// made. The start opens them again, for a key can go meanwhile.
    ///
    /// `launch` is the plain variables of the space's settings, which win
    /// over a value of the Hub's as in [`Deployer::generated_env`].
    pub(crate) async fn stored_values_open(
        &self,
        space: &Space,
        plan: &VersionPlan,
        launch: &Env,
    ) -> Result<()> {
        let of_the_plan = match plan {
            VersionPlan::Service(plan) => &plan.launch.env,
            VersionPlan::Job(job) if job.run_on_deploy => &job.run.env,
            // It starts nothing now. Its secrets can be set before it runs.
            VersionPlan::Job(_) => return Ok(()),
        };
        let secrets = self.inner.store.list_secrets(space.id).await?;
        for secret in &secrets {
            self.open_secret(secret)?;
        }
        for name in plan.environment().map_or(&[][..], names_for) {
            let given = launch.contains_key(*name)
                || of_the_plan.contains_key(*name)
                || secrets.iter().any(|secret| secret.name == **name);
            if !given && let Some(stored) = self.generated_value(space, name).await? {
                self.open_generated_value(&stored)?;
            }
        }
        Ok(())
    }

    /// The names of the variables that the Hub's own values give the space's
    /// active version now ([`Deployer::generated_env`]). Nothing is made or
    /// opened for it.
    pub async fn provided_by_hub(&self, space: &Space) -> Result<Vec<String>> {
        let store = &self.inner.store;
        let Some(version_id) = space.active_version_id else {
            return Ok(Vec::new());
        };
        let Some(version) = store.version(version_id).await? else {
            return Ok(Vec::new());
        };
        // Its plan is not the one that was stored (C13, §7).
        if version.not_understood.is_some() {
            return Ok(Vec::new());
        }
        let names = version.plan.environment().map_or(&[][..], names_for);
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let of_the_plan = match &version.plan {
            VersionPlan::Service(plan) => &plan.launch.env,
            VersionPlan::Job(plan) => &plan.run.env,
        };
        let plain = [
            &space.settings.launch.env,
            &version.plan.defaults().launch.env,
            of_the_plan,
        ];
        let secrets = store.list_secrets(space.id).await?;
        Ok(names
            .iter()
            .filter(|name| !plain.iter().any(|source| source.contains_key(**name)))
            .filter(|name| !secrets.iter().any(|secret| secret.name == **name))
            .map(|name| (*name).to_owned())
            .collect())
    }

    async fn generated_value(&self, space: &Space, name: &str) -> Result<Option<GeneratedValue>> {
        let stored = self.inner.store.generated_values(space.id).await?;
        Ok(stored.into_iter().find(|value| value.name == name))
    }

    fn make_generated_value(&self, space: &Space, name: &str) -> Result<GeneratedValue> {
        let binding = generated_value_binding(&space.id.to_string(), name);
        let (key_id, ciphertext) = random_key_base()
            .and_then(|value| self.inner.sealer.seal(value.as_bytes(), &binding))
            .map_err(|e| {
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!(
                        "the Hub cannot make and encrypt a value for `{name}` ({e}); check the \
                         Hub's keys directory"
                    ),
                )
            })?;
        Ok(GeneratedValue {
            space_id: space.id,
            name: name.to_owned(),
            created_at: self.now(),
            key_id,
            ciphertext,
        })
    }

    /// The value is wiped when it is dropped.
    fn open_generated_value(
        &self,
        value: &GeneratedValue,
    ) -> Result<impl std::ops::Deref<Target = Vec<u8>> + use<S>> {
        let binding = generated_value_binding(&value.space_id.to_string(), &value.name);
        self.inner
            .sealer
            .open(&value.key_id, &value.ciphertext, &binding)
            .map_err(|e| {
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!(
                        "the value the Hub made for `{}` cannot be opened ({e}). Either the \
                         operator restores the key file with id `{}` in the keys directory, or \
                         you set a secret of that name or, where the Hub refuses secrets, a \
                         plain variable of that name in `[launch] env`, which is used in its \
                         place; visitors then sign in again",
                        value.name, value.key_id
                    ),
                )
            })
    }
}
