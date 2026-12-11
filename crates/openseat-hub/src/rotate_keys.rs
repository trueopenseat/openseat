//! `openseat-hub rotate-keys`: adds a secret-encryption key and seals every
//! stored secret value again under it: space secrets, integrations' client
//! secrets, connections' tokens, push hooks' secrets and notifications'
//! addresses and secrets. Run while the Hub is stopped.

use crate::config;
use openseat_secrets::{
    Keys, hook_secret_binding, notify_secret_binding, notify_url_binding, secret_binding,
};
use openseat_store::HubStore;
use openseat_store::model::NotifySealed;
use openseat_store::repo::{HookRepo, IntegrationRepo, NotifyRepo};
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
        "Added key {added}. Sealed again under it: {secrets} space secret(s), {hooks} push hook \
         secret(s), {notifications} notification address(es) and secret(s), and {others} \
         client secret(s) and connection token set(s).{skipped}\nOlder keys stay in {} so that a backup \
         made before can still be opened; remove one only when no backup needs it.\n",
        dir.display()
    ))
}
