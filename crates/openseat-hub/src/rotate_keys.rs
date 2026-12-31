//! `openseat-hub rotate-keys`: adds a secret-encryption key and seals every
//! stored secret value again under it: space secrets, the values the Hub made
//! for spaces, integrations' client secrets, connections' tokens, push hooks'
//! secrets and notifications' addresses and secrets. Run while the Hub is
//! stopped.
//!
//! With `--agent-authority STEP` (or `--compromised`) it rotates the
//! authority of the agents instead, in the three steps of C27 (stage 6,
//! piece 6.1-B): the step is allowed by what the database records of each
//! open remote instance, and the set of authorities in the keys directory
//! is changed. A Hub that starts afterwards sends each agent what its set
//! needs and drops what it no longer has. The same steps on a running
//! machine, with the pods deleted by `--replace` and the open exchanges
//! counted for `--now`, are `openseat_exec::remote::rotation::Rotation`;
//! the kind that makes pods gives the command its cluster.

use crate::agent_authority;
use crate::config;
use openseat_secrets::{
    Keys, generated_value_binding, hook_secret_binding, notify_secret_binding, notify_url_binding,
    secret_binding,
};
use openseat_store::HubStore;
use openseat_store::model::NotifySealed;
use openseat_store::repo::{GeneratedRepo, HookRepo, IntegrationRepo, NotifyRepo, SpaceRepo};
use openseat_types::config::HubConfig;

/// Rotates the keys. Returns what to print.
pub async fn run(config: &HubConfig) -> Result<String, String> {
    // The database belongs to one process: a running Hub holds it (the
    // SQLite file's lock, or the `hub` lease on PostgreSQL), and this
    // fails before any key is added or any value resealed.
    let opened = crate::database::open_for_command(config, "openseat-hub rotate-keys").await?;
    let result = rotate(config, &opened.store).await;
    opened.finish().await;
    result
}

async fn rotate(config: &HubConfig, store: &HubStore) -> Result<String, String> {
    let dir = &config.server.keys_dir;
    let added = Keys::add_secret_key(dir).map_err(|e| format!("a key cannot be added: {e}"))?;
    let keys = Keys::load_or_create(dir).map_err(|e| format!("the keys cannot be read: {e}"))?;
    let sealer = keys.sealer();
    let current = sealer.current_key_id();
    let mut secrets = 0;
    for secret in store.list_all_secrets().await.map_err(|e| e.to_string())? {
        if secret.key_id == current {
            continue;
        }
        let binding = secret_binding(&secret.space_id.to_string(), &secret.name);
        let plain = sealer
            .open(&secret.key_id, &secret.ciphertext, &binding)
            .map_err(|e| format!("a secret of a space cannot be opened: {e}"))?;
        let (key_id, ciphertext) = sealer
            .seal(&plain, &binding)
            .map_err(|e| format!("a secret cannot be sealed: {e}"))?;
        if store
            .reseal_secret(
                secret.space_id,
                &secret.name,
                &secret.key_id,
                &key_id,
                &ciphertext,
            )
            .await
            .map_err(|e| e.to_string())?
        {
            secrets += 1;
        }
    }
    // The values the Hub made for spaces, each bound to their own table. One
    // that does not open (a database copied without its keys) is left and
    // named: nobody can delete it but with its space, so it must not keep
    // the rest from being sealed again.
    let mut generated = 0;
    let mut left = Vec::new();
    for value in store
        .list_all_generated_values()
        .await
        .map_err(|e| e.to_string())?
    {
        if value.key_id == current {
            continue;
        }
        let binding = generated_value_binding(&value.space_id.to_string(), &value.name);
        let Ok(plain) = sealer.open(&value.key_id, &value.ciphertext, &binding) else {
            let space = store
                .space(value.space_id)
                .await
                .map_err(|e| e.to_string())?
                .map_or_else(|| value.space_id.to_string(), |s| s.name.to_string());
            left.push(format!("{} of the space {space}", value.name));
            continue;
        };
        let (key_id, ciphertext) = sealer
            .seal(&plain, &binding)
            .map_err(|e| format!("a value the Hub made for a space cannot be sealed: {e}"))?;
        if store
            .reseal_generated_value(
                value.space_id,
                &value.name,
                &value.key_id,
                &key_id,
                &ciphertext,
            )
            .await
            .map_err(|e| e.to_string())?
        {
            generated += 1;
        }
    }
    // The secrets of push hooks, each bound to its row (webhooks, C21).
    let mut hooks = 0;
    for hook in store.sealed_hooks().await.map_err(|e| e.to_string())? {
        let (Some(old), Some(sealed)) = (&hook.secret_key_id, &hook.secret_ciphertext) else {
            continue;
        };
        if *old == current {
            continue;
        }
        let binding = hook_secret_binding(&hook.id.to_string());
        let plain = sealer
            .open(old, sealed, &binding)
            .map_err(|e| format!("the secret of a hook cannot be opened: {e}"))?;
        let (key_id, ciphertext) = sealer
            .seal(&plain, &binding)
            .map_err(|e| format!("the secret of a hook cannot be sealed: {e}"))?;
        if store
            .reseal_hook(hook.id, old, &key_id, &ciphertext)
            .await
            .map_err(|e| e.to_string())?
        {
            hooks += 1;
        }
    }
    // The address and the signing secret of each notification, each bound
    // to its row and column.
    let mut notifications = 0;
    for notify in store
        .sealed_notifications()
        .await
        .map_err(|e| e.to_string())?
    {
        let space = notify.space_id.to_string();
        for (which, binding, old, sealed) in [
            (
                NotifySealed::Address,
                notify_url_binding(&space),
                &notify.url_key_id,
                &notify.url_ciphertext,
            ),
            (
                NotifySealed::Secret,
                notify_secret_binding(&space),
                &notify.secret_key_id,
                &notify.secret_ciphertext,
            ),
        ] {
            if *old == current {
                continue;
            }
            let plain = sealer
                .open(old, sealed, &binding)
                .map_err(|e| format!("a notification cannot be opened: {e}"))?;
            let (key_id, ciphertext) = sealer
                .seal(&plain, &binding)
                .map_err(|e| format!("a notification cannot be sealed: {e}"))?;
            if store
                .reseal_notify(notify.space_id, which, old, &key_id, &ciphertext)
                .await
                .map_err(|e| e.to_string())?
            {
                notifications += 1;
            }
        }
    }
    let left = if left.is_empty() {
        String::new()
    } else {
        format!(
            "\n{} value(s) the Hub made could not be opened and were left as they are: {}.",
            left.len(),
            left.join(", ")
        )
    };
    crate::listener::install_crypto_provider();
    let integrations = openseat_integrations::Integrations::new(
        store.clone(),
        sealer,
        config::integrations_settings(config)?,
    )?;
    let (others, skipped) = integrations.reseal_all().await.map_err(|e| e.message)?;
    let skipped = if skipped == 0 {
        String::new()
    } else {
        format!(
            "\n{skipped} connection(s) could not be opened and were left as they are; their \
             users must connect again."
        )
    };
    Ok(format!(
        "Added key {added}. Sealed again under it: {secrets} space secret(s), {generated} \
         value(s) the Hub made for a space, {hooks} push hook secret(s), {notifications} \
         notification address(es) and secret(s), and {others} client secret(s) and connection \
         token set(s).{left}{skipped}\nOlder keys stay in {} so that a backup made before can \
         still be opened; remove one only when no backup needs it.\n",
        dir.display()
    ))
}

/// What `rotate-keys` is asked for the agents' authority.
#[derive(Clone, Copy, Debug, Default)]
pub struct AuthorityArgs {
    /// 1, 2 or 3; `None` with `compromised` is all three.
    pub step: Option<u8>,
    pub replace: bool,
    pub now: bool,
    pub compromised: bool,
    /// Step 2 goes on though the relay does not list the new authority
    /// (C87).
    pub force: bool,
}

/// What a step needs the cluster for, when this build has none to give.
fn no_cluster(what: &str) -> String {
    format!(
        "{what} The Hub of this release has no cluster client, so `--replace` cannot restart \
         them; stop them first, or run the step again when they have confirmed."
    )
}

/// Step 2 and the relay (C87): for each `kubernetes` entry that reaches its
/// agents through a relay, asks the relay by a `list` frame which
/// authorities it holds. Refused unless the new one is among them, or
/// `--force`; a relay that cannot be asked refuses the step as well. No
/// open instance is needed: nothing is opened. Nothing is asked of an
/// entry on the direct route.
async fn relay_gate(
    config: &HubConfig,
    installation: &str,
    set: &openseat_exec::remote::authority::AuthoritySet,
    new: &str,
    args: AuthorityArgs,
) -> Result<Option<String>, String> {
    use openseat_exec::remote::authority::{Authorities, DEFAULT_CERT_LIFE, HubCredentials};
    use openseat_exec::remote::relay::RelayRoute;
    use openseat_exec::remote::rotation::{Options, gate_by_relay};
    let mut notes = Vec::new();
    for entry in config.kubernetes_entries() {
        let Some(relay) = entry.kubernetes_relay() else {
            continue;
        };
        let creds = HubCredentials::new(
            Authorities::new(set.clone()),
            "rotate-keys",
            installation,
            DEFAULT_CERT_LIFE,
        );
        let route = RelayRoute::new(
            relay.address,
            std::time::Duration::from_millis(relay.connect_timeout.as_millis()),
        );
        let opts = Options {
            force: args.force,
            ..Options::default()
        };
        match gate_by_relay(&creds, &route, new, opts).await {
            Ok(Some(note)) => notes.push(format!("The relay of `{}`: {note}.", entry.name)),
            Ok(None) => {}
            Err(e) => return Err(format!("backend `{}`: {e}", entry.name)),
        }
    }
    Ok((!notes.is_empty()).then(|| notes.join("\n")))
}

/// Rotates the authority of the agents, with the Hub stopped.
pub async fn run_authority(config: &HubConfig, args: AuthorityArgs) -> Result<String, String> {
    if (args.replace || args.now) && args.step.is_none() && !args.compromised {
        return Err("--replace and --now go with --agent-authority STEP or --compromised".into());
    }
    let opened = crate::database::open_for_command(config, "openseat-hub rotate-keys").await?;
    let result = authority_steps(config, &opened.store, args).await;
    opened.finish().await;
    result
}

async fn authority_steps(
    config: &HubConfig,
    store: &HubStore,
    args: AuthorityArgs,
) -> Result<String, String> {
    use openseat_exec::remote::authority::AuthorityKey;
    use openseat_exec::remote::rotation::{not_only, unconfirmed_connection, unconfirmed_trust};
    use openseat_store::repo::RemoteRepo;
    let dir = &config.server.keys_dir;
    let set = agent_authority::load_or_create(dir)?;
    let rows = store
        .remote_instances(None, true)
        .await
        .map_err(|e| e.to_string())?;
    let names = |ids: &[openseat_types::id::InstanceId]| {
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::new();
    let mut set = set;
    if args.compromised {
        return compromised(dir, store, &set, &rows).await;
    }
    let steps: Vec<u8> = vec![args.step.unwrap_or(1)];
    for step in steps {
        match step {
            1 => {
                if set.entries().len() > 1 && set.signing_index() == 0 {
                    out.push_str(
                        "Step 1 was done: the new authority is kept beside the old. A Hub that \
                         starts sends its certificate to every agent that answers.\n",
                    );
                } else if set.entries().len() > 1 {
                    return Err(
                        "step 1 is refused: the new authority already signs; run step 3".into(),
                    );
                } else {
                    let key = AuthorityKey::generate("openseat agent authority")
                        .map_err(|e| e.to_string())?;
                    let fp = key.fingerprint().to_owned();
                    set = set.with(key);
                    agent_authority::save(dir, &set)?;
                    out.push_str(&format!(
                        "Step 1: made the authority {fp}. Start the Hub: it sends the certificate \
                         to every agent that answers. When every instance has confirmed, run step 2.\n"
                    ));
                }
            }
            2 => {
                if set.entries().len() < 2 || set.signing_index() != 0 {
                    return Err(
                        "step 2 is refused: run step 1 first, and not twice after it".into(),
                    );
                }
                let new = set.entries()[set.entries().len() - 1]
                    .fingerprint()
                    .to_owned();
                let missing = unconfirmed_trust(&rows, &new);
                if !missing.is_empty() {
                    let what = format!(
                        "Step 2 is refused: {} instance(s) have not confirmed the new authority: {}.",
                        missing.len(),
                        names(&missing)
                    );
                    return Err(if args.replace {
                        no_cluster(&what)
                    } else {
                        format!("{what} Start the Hub so that it reaches them, or give --replace.")
                    });
                }
                // C87: with a relay in the way, the relay must carry the
                // connections of certificates issued under the new
                // authority. The list is the relay's own word, so this is
                // advisory: `--force` goes on.
                // The installation's id is read only where an entry uses
                // the relay: a rotation on the direct route needs none.
                if config
                    .kubernetes_entries()
                    .iter()
                    .any(|e| e.kubernetes_relay().is_some())
                {
                    let installation = store
                        .installation_id()
                        .await
                        .map_err(|e| format!("the installation's id cannot be read: {e}"))?;
                    if let Some(note) = relay_gate(config, &installation, &set, &new, args).await? {
                        out.push_str(&format!("{note}\n"));
                    }
                }
                set = set
                    .signing_with(&new)
                    .ok_or("the new authority is not in the set")?;
                agent_authority::save(dir, &set)?;
                out.push_str(&format!(
                    "Step 2: the Hub signs with {new} and keeps the old authority trusted. Start \
                     the Hub: it opens a connection under the new one to every instance. When \
                     every instance has one, run step 3.\n"
                ));
            }
            _ => {
                if set.entries().len() < 2 {
                    // Step 3 again, after a Hub has run: the instances
                    // whose agent has not confirmed that it dropped the
                    // old authority are named, for as long as there are
                    // any. An agent that keeps an authority the Hub has
                    // dropped still accepts whoever holds that key.
                    let only = set.signing().fingerprint().to_owned();
                    let kept = not_only(&rows, &only);
                    if kept.is_empty() {
                        return Err(
                            "step 3 is refused: there is one authority, and no instance is \
                             recorded as trusting another; run step 1 to begin a rotation"
                                .into(),
                        );
                    }
                    return Err(format!(
                        "Step 3 is not finished: {} instance(s) have not confirmed that they \
                         trust {only} alone: {}. Start the Hub so that it reaches them; one \
                         that does not confirm is to be stopped, and is replaced by a step 3 \
                         with --replace on a Hub that runs.",
                        kept.len(),
                        names(&kept)
                    ));
                }
                if set.signing_index() == 0 {
                    return Err(
                        "step 3 is refused: the new authority does not sign yet; run step 2".into(),
                    );
                }
                let new = set.signing().fingerprint().to_owned();
                let missing = unconfirmed_connection(&rows, &new);
                if !missing.is_empty() {
                    let what = format!(
                        "Step 3 is refused: {} instance(s) have not confirmed a connection under \
                         the new authority: {}.",
                        missing.len(),
                        names(&missing)
                    );
                    return Err(if args.replace {
                        no_cluster(&what)
                    } else {
                        format!(
                            "{what} Start the Hub so that it connects to them, or give --replace."
                        )
                    });
                }
                // With the Hub stopped no exchange is open, so `--now` has
                // nothing to end.
                set = set.only_signing();
                agent_authority::save(dir, &set)?;
                out.push_str(&format!(
                    "Step 3: the old authority is dropped from the keys. A Hub that starts drops \
                     it from every agent, which closes the connections it issued. {new} remains. \
                     Run step 3 again afterwards: it names every instance whose agent has not \
                     confirmed the drop.\n"
                ));
            }
        }
    }
    Ok(out)
}

/// `--compromised` with the Hub stopped (C27, C51). Whoever holds a stolen
/// key is shut out only by an authority that did not exist when the key
/// was taken, so one is always made, and every earlier one is dropped: a
/// rotation that was under way does not shorten this, since its new
/// authority may have been taken with the old.
///
/// The agents of the open instances trust the earlier authorities and
/// cannot be told otherwise from here, so none of them can be shown clean:
/// every one is recorded as ending for `backend.authority_rotated` before
/// the keys change, and the Hub that starts deletes its pod. All of it or
/// nothing: when a row cannot be written the keys stay as they were, and
/// the command is run again.
async fn compromised(
    dir: &std::path::Path,
    store: &HubStore,
    set: &openseat_exec::remote::authority::AuthoritySet,
    rows: &[openseat_types::remote::RemoteInstance],
) -> Result<String, String> {
    use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet};
    use openseat_exec::remote::machine::reason;
    use openseat_store::repo::RemoteRepo;
    use openseat_types::remote::{RemoteChange, RemoteState};
    let key = AuthorityKey::generate("openseat agent authority").map_err(|e| e.to_string())?;
    let new = key.fingerprint().to_owned();
    let dropped = set.fingerprints().join(", ");
    let mut ended = Vec::new();
    for row in rows.iter().filter(|r| r.state != RemoteState::Closed) {
        let ending = RemoteChange::Stopping {
            reason: Some(reason::AUTHORITY_ROTATED.to_owned()),
            detail: Some("the authority of its agent was compromised".to_owned()),
        };
        // `false` is a row that is being stopped already, or was closed
        // meanwhile: its pod is deleted all the same.
        store
            .change_remote_instance(&row.id, &row.member_id, row.owner_epoch, &ending)
            .await
            .map_err(|e| {
                format!(
                    "instance {} could not be recorded as ending ({e}); the keys were not \
                     changed. Run the command again.",
                    row.id
                )
            })?;
        ended.push(row.id.to_string());
    }
    agent_authority::save(dir, &AuthoritySet::single(key))?;
    let mut out = format!(
        "Made the authority {new} and dropped every earlier one ({dropped}). The Hub signs \
         with {new} alone.\n"
    );
    if !ended.is_empty() {
        out.push_str(&format!(
            "{} open instance(s) run agents that trust a dropped authority and are recorded as \
             ending (backend.authority_rotated): {}. The Hub that starts deletes their pods and \
             starts them again when they are next used. Until it has, whoever holds a dropped \
             key can still reach those pods: start the Hub now, or delete the pods yourself.\n",
            ended.len(),
            ended.join(", ")
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet};

    fn relay_config(address: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\n\
             [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n\n\
             [[backends]]\nname = \"k8s\"\nkind = \"kubernetes\"\ndefault = true\n\
             namespace = \"c\"\nvolume_claim = \"v\"\narchitecture = \"amd64\"\n\
             agent_image = \"r.example.com/a@sha256:{}\"\nmax_instances = 2\nmax_memory = \"1GiB\"\n\
             api_server = \"https://192.0.2.20:6443\"\napi_ca_file = \"ca\"\n\
             api_token_file = \"t\"\nagent_route = \"relay\"\n\
             relay_address = \"{address}\"\nrelay_connect_timeout = \"2s\"\n",
            "0".repeat(64)
        ))
        .unwrap()
    }

    /// The value the Hub made for a space is sealed again under the new key
    /// as the secrets are, and opens to what it was; a second rotation takes
    /// it on once more. A row that holds the ciphertext of a secret of the
    /// same name ends the rotation: it is bound to the other table.
    #[tokio::test]
    async fn rotate_keys_seals_it_again() {
        use openseat_store::model::{GeneratedValue, SecretChange};
        use openseat_store::repo::{AccessRepo, UserRepo};
        const NAME: &str = "SECRET_KEY_BASE";
        let dir = tempfile::tempdir().unwrap();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\ndata_dir = \"{0}/data\"\n\
             keys_dir = \"{0}/keys\"\n\n\
             [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\n\
             [[interpreters.python]]\nversion = \"3.12\"\npath = \"/usr/bin/python3.12\"\n",
            dir.path().display()
        ))
        .unwrap();
        let path = dir.path().join("hub.db");
        let store: HubStore = openseat_store::sqlite::SqliteStore::open(&path, 1)
            .await
            .unwrap()
            .into();
        let ada = openseat_store::conformance::user("ada");
        store.insert_user(&ada).await.unwrap();
        let space = openseat_store::conformance::space("sales", &ada);
        store.insert_space(&space).await.unwrap();
        let id = space.id.to_string();

        let keys = Keys::load_or_create(&config.server.keys_dir).unwrap();
        let binding = generated_value_binding(&id, NAME);
        let (key_id, ciphertext) = keys.sealer().seal(b"made once", &binding).unwrap();
        let made = GeneratedValue {
            space_id: space.id,
            name: NAME.to_owned(),
            created_at: 7,
            key_id,
            ciphertext,
        };
        assert!(store.insert_generated_value_if_absent(&made).await.unwrap());
        let theirs = secret_binding(&id, NAME);
        let (key_id, ciphertext) = keys.sealer().seal(b"the publisher's", &theirs).unwrap();
        let set = SecretChange::Set {
            name: NAME.to_owned(),
            key_id,
            ciphertext,
        };
        store.change_secret(space.id, &set, 8).await.unwrap();

        for key in ["2", "3"] {
            let said = rotate(&config, &store).await.unwrap();
            assert!(
                said.contains(&format!("Added key {key}"))
                    && said.contains("1 space secret(s), 1 value(s) the Hub made for a space"),
                "{said}"
            );
            let now = store.generated_values(space.id).await.unwrap().remove(0);
            assert_eq!((now.key_id.as_str(), now.created_at), (key, 7));
            let sealer = Keys::load_or_create(&config.server.keys_dir)
                .unwrap()
                .sealer();
            let plain = sealer.open(key, &now.ciphertext, &binding).unwrap();
            assert_eq!(plain.as_slice(), b"made once");
        }

        // A value that does not open, here a secret moved into its place,
        // is left and named; what comes after it is sealed again: another
        // space's value, whose id is greater, and a push hook.
        let secret = store.secret(space.id, NAME).await.unwrap().unwrap();
        assert!(
            store
                .reseal_generated_value(space.id, NAME, "3", "3", &secret.ciphertext)
                .await
                .unwrap()
        );
        let broken = store.generated_values(space.id).await.unwrap();
        let mut other = openseat_store::conformance::space("api-1", &ada);
        while other.id.to_string() <= id {
            other.id = openseat_types::id::SpaceId::new();
        }
        store.insert_space(&other).await.unwrap();
        let sealer = Keys::load_or_create(&config.server.keys_dir)
            .unwrap()
            .sealer();
        let binding = generated_value_binding(&other.id.to_string(), NAME);
        let (key_id, ciphertext) = sealer.seal(b"theirs", &binding).unwrap();
        let theirs = GeneratedValue {
            space_id: other.id,
            key_id,
            ciphertext,
            ..made
        };
        assert!(
            store
                .insert_generated_value_if_absent(&theirs)
                .await
                .unwrap()
        );
        let mut hook = openseat_store::conformance::hooks::git_hook(other.id, &ada, "push");
        let hook_binding = hook_secret_binding(&hook.id.to_string());
        let (key_id, ciphertext) = sealer.seal(b"the hook's", &hook_binding).unwrap();
        (hook.secret_key_id, hook.secret_ciphertext) = (Some(key_id), Some(ciphertext));
        store.insert_hook(&hook, 8).await.unwrap();

        let said = rotate(&config, &store).await.unwrap();
        assert!(
            said.contains("1 value(s) the Hub made for a space, 1 push hook secret(s)")
                && said.contains(&format!(
                    "1 value(s) the Hub made could not be opened and were left as they are: \
                     {NAME} of the space sales."
                )),
            "{said}"
        );
        assert!(!said.contains("the publisher's"), "{said}");
        assert_eq!(store.generated_values(space.id).await.unwrap(), broken);
        let sealer = Keys::load_or_create(&config.server.keys_dir)
            .unwrap()
            .sealer();
        let now = store.generated_values(other.id).await.unwrap().remove(0);
        assert_eq!(now.key_id, "4");
        let plain = sealer.open("4", &now.ciphertext, &binding).unwrap();
        assert_eq!(plain.as_slice(), b"theirs");
        let now = store.hook(hook.id).await.unwrap().unwrap();
        assert_eq!(now.secret_key_id.as_deref(), Some("4"));
        let sealed = now.secret_ciphertext.unwrap();
        let plain = sealer.open("4", &sealed, &hook_binding).unwrap();
        assert_eq!(plain.as_slice(), b"the hook's");
        store.close().await;
    }

    /// [6.4-E] The step-2 gate asks the relay whether or not any instance
    /// is open (there are none here): a relay that cannot be asked refuses
    /// the step, and `--force` goes on saying so.
    #[tokio::test]
    async fn the_gate_asks_the_relay_with_no_instance_and_refuses_one_that_is_silent() {
        let set = AuthoritySet::single(AuthorityKey::generate("a").unwrap());
        let new = set.signing().fingerprint().to_owned();
        let config = relay_config("127.0.0.1:1");
        let args = AuthorityArgs {
            step: Some(2),
            replace: false,
            now: false,
            compromised: false,
            force: false,
        };
        let e = relay_gate(&config, "inst", &set, &new, args)
            .await
            .unwrap_err();
        assert!(
            e.contains("could not be asked") && e.contains("outside.relay.hubAuthorities"),
            "{e}"
        );
        let forced = AuthorityArgs {
            force: true,
            ..args
        };
        let note = relay_gate(&config, "inst", &set, &new, forced)
            .await
            .unwrap()
            .unwrap();
        assert!(note.contains("--force") && note.contains("`k8s`"), "{note}");
        // The direct route asks nothing.
        let mut direct = relay_config("127.0.0.1:1");
        let entry = direct.backends.first_mut().unwrap();
        entry.agent_route = Some(openseat_types::config::AgentRoute::Direct);
        entry.relay_address = None;
        entry.relay_connect_timeout = None;
        assert_eq!(
            relay_gate(&direct, "inst", &set, &new, args).await,
            Ok(None)
        );
    }
}
