//! `openseat-hub rotate-keys`: adds a secret-encryption key and seals every
//! stored secret value again under it: space secrets, integrations' client
//! secrets and connections' tokens. Run while the Hub is stopped.

use crate::config;
use openseat_secrets::{Keys, secret_binding};
use openseat_store::HubStore;
use openseat_store::repo::IntegrationRepo;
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
        "Added key {added}. Sealed again under it: {secrets} space secret(s), and {others} \
         client secret(s) and connection token set(s).{skipped}\nOlder keys stay in {} so that a backup \
         made before can still be opened; remove one only when no backup needs it.\n",
        dir.display()
    ))
}
