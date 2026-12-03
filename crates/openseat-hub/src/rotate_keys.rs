//! `openseat-hub rotate-keys`: adds a secret-encryption key and seals every
//! stored secret value again under it: space secrets, integrations' client
//! secrets and connections' tokens. Run while the Hub is stopped.

use crate::config;
use crate::state::now_ms;
use openseat_secrets::{Keys, secret_binding};
use openseat_store::repo::IntegrationRepo;
use openseat_store::sqlite::SqliteStore;
use openseat_types::config::HubConfig;

/// Rotates the keys. Returns what to print.
pub async fn run(config: &HubConfig) -> Result<String, String> {
    let layout = config::layout(config);
    // The database belongs to one process: a running Hub holds it, and
    // this fails.
    let store = SqliteStore::open(&layout.database(), now_ms())
        .await
        .map_err(|e| {
            format!("the database cannot be opened: {e}\nRun `rotate-keys` while the Hub service is stopped.")
        })?;
    let result = rotate(config, &store).await;
    store.close().await;
    result
}

async fn rotate(config: &HubConfig, store: &SqliteStore) -> Result<String, String> {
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
