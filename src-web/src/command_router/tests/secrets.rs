use super::*;
use crate::commands::{encrypted_store, translate};

fn translate_config(endpoint: &str, key: &str) -> Value {
    json!({"type":"llm","endpoint":endpoint,"api_key":key,"model":"local-test","mode":"completions"})
}

async fn save_translate(state: &TestState, config: Value) {
    let (status, result) = command(
        state,
        "save_translate_config",
        json!({
            "provider_type":"untrusted-type","config":config.to_string(),"is_enabled":true
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
}

fn stored_translation(state: &TestState) -> Value {
    let config = state.store.get_translate_config().unwrap().unwrap();
    serde_json::from_str(
        &translate::decrypt_config_with_store(&state.crypto, &state.store, &config.config).unwrap(),
    )
    .unwrap()
}

fn stored_backup_config(state: &TestState) -> Value {
    let bytes =
        encrypted_store::load_secure_user_data(&state.crypto, &state.store, "auto-backup-config")
            .unwrap()
            .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn config_responses_mask_secrets_and_blank_saves_preserve_only_matching_targets() {
    let state = TestState::new();
    let endpoint = "https://translate.example.invalid/v1";
    save_translate(&state, translate_config(endpoint, "test-api-secret")).await;
    let (status, result) = command(&state, "get_translate_config", json!({}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["provider_type"], "llm");
    assert!(!result.to_string().contains("test-api-secret"));
    let masked: Value = serde_json::from_str(result["config"].as_str().unwrap()).unwrap();
    assert_eq!(masked["has_api_key"], true);
    assert_eq!(masked["api_key"], "");
    save_translate(&state, translate_config(endpoint, "")).await;
    assert_eq!(stored_translation(&state)["api_key"], "test-api-secret");
    save_translate(
        &state,
        translate_config("https://changed.example.invalid/v1", ""),
    )
    .await;
    assert_eq!(stored_translation(&state)["api_key"], "");

    let mut config = json!({"url":"https://dav.example.invalid/backup","username":"user","password":"test-dav-secret",
        "secret_passphrase":"test backup passphrase","interval_minutes":60,"enabled":false});
    assert_eq!(
        command(
            &state,
            "save_auto_backup_config",
            json!({"config":config}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, masked) = command(&state, "load_auto_backup_config", json!({}), true).await;
    assert_eq!(masked["has_password"], true);
    assert_eq!(masked["has_secret_passphrase"], true);
    assert!(masked.get("password").is_none());
    assert!(masked.get("secret_passphrase").is_none());
    config["password"] = json!("");
    config["secret_passphrase"] = json!("");
    assert_eq!(
        command(
            &state,
            "save_auto_backup_config",
            json!({"config":config}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(stored_backup_config(&state)["password"], "test-dav-secret");
    assert_eq!(
        stored_backup_config(&state)["secret_passphrase"],
        "test backup passphrase"
    );
    config["url"] = json!("https://changed.example.invalid/backup");
    config["secret_passphrase"] = Value::Null;
    assert_eq!(
        command(
            &state,
            "save_auto_backup_config",
            json!({"config":config}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(stored_backup_config(&state)["password"], "");
    assert!(stored_backup_config(&state)["secret_passphrase"].is_null());
}

#[tokio::test]
async fn encrypted_backup_restores_authenticated_config_and_preserves_saved_weak_passphrases() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Imap);
    encrypted_store::store_account_auth_data(
        &state.crypto,
        &state.store,
        "a",
        br#"{"imap":{"password":"test-mail-secret"}}"#,
    )
    .unwrap();
    let endpoint = "https://translate.example.invalid/v1";
    save_translate(&state, translate_config(endpoint, "test-api-secret")).await;
    let (status, result) = command(
        &state,
        "export_backup_file",
        json!({"secret_passphrase":"test backup passphrase"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let text = result.as_str().unwrap();
    assert!(!text.contains("test-mail-secret"));
    assert!(!text.contains("test-api-secret"));
    let mut backup: Value = serde_json::from_str(text).unwrap();
    assert_eq!(backup["encrypted_secrets"]["kdf"], "argon2id");
    let restored = TestState::new();
    assert_eq!(
        command(
            &restored,
            "import_backup_file",
            json!({"data":text,"secret_passphrase":"wrong passphrase"}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(restored.store.list_accounts().unwrap().is_empty());
    backup["translate_config"]["config"] =
        json!(
            translate_config("https://injected.example.invalid/v1", "injected-secret").to_string()
        );
    backup["translate_config"]["provider_type"] = json!("injected-provider");
    let (status, result) = command(
        &restored,
        "import_backup_file",
        json!({"data":backup.to_string(),"secret_passphrase":"test backup passphrase"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(stored_translation(&restored)["endpoint"], endpoint);
    assert_eq!(stored_translation(&restored)["api_key"], "test-api-secret");
    assert_eq!(
        restored
            .store
            .get_translate_config()
            .unwrap()
            .unwrap()
            .provider_type,
        "llm"
    );

    let config = json!({"url":"https://dav.example.invalid/backup","username":"user","password":"test-dav-secret",
        "secret_passphrase":"short","interval_minutes":60,"enabled":false});
    encrypted_store::store_secure_user_data(
        &state.crypto,
        &state.store,
        "auto-backup-config",
        &serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let (_, view) = command(&state, "load_auto_backup_config", json!({}), true).await;
    assert_eq!(view["secret_passphrase_is_weak"], true);
    let (status, kept) = command(
        &state,
        "export_backup_file",
        json!({"secret_passphrase":""}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(
        command(
            &state,
            "export_backup_file",
            json!({"secret_passphrase":"short"}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}
