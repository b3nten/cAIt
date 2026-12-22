use crate::codex::Tokens as CodexTokens;
use async_trait::async_trait;
use cait_auth::Keychain;
use cait_core::{
    CompletionRequest, CompletionStream, Model, ModelError, ModelSpec,
    model::genai::{GenaiModel, Provider},
};
use cait_protocol::{ProviderInfo, ProviderRegistration};
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{sync::Mutex, task::spawn_blocking};

const CATALOG: &str = "https://models.dev/api.json";
const MAX_CATALOG_BYTES: usize = 64 * 1024 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn native(id: &str) -> Option<Provider> {
    match id {
        "openrouter" => Some(Provider::open_router()),
        "google" => Provider::named("gemini"),
        "fireworks-ai" => Provider::named("fireworks"),
        "togetherai" => Provider::named("together"),
        name if name.starts_with("genai_") => None,
        _ => Provider::named(id),
    }
}

fn catalog_id(id: &str) -> &str {
    if id == "codex" { "openai" } else { id }
}

#[derive(Clone, Serialize, Deserialize)]
struct Registered {
    info: ProviderInfo,
    #[serde(default)]
    context_windows: BTreeMap<String, u32>,
    account: Option<String>,
    #[serde(skip)]
    refresh: Arc<Mutex<()>>,
}

#[derive(Deserialize)]
struct CatalogEntry {
    #[serde(default)]
    models: BTreeMap<String, CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    limit: Option<ModelLimits>,
}

#[derive(Deserialize)]
struct ModelLimits {
    context: Option<u32>,
}

fn parse_catalog(id: &str, bytes: &[u8]) -> io::Result<Registered> {
    let mut catalog: BTreeMap<String, CatalogEntry> = serde_json::from_slice(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid models.dev catalog"))?;
    let entry = catalog
        .remove(catalog_id(id))
        .ok_or_else(|| invalid("unknown models.dev provider ID"))?;
    let models: Vec<_> = entry
        .models
        .keys()
        .filter(|name| {
            !name.trim().is_empty() && !name.contains("::") && !name.chars().any(char::is_control)
        })
        .cloned()
        .collect();
    if models.is_empty() {
        return Err(invalid("provider has no models in the catalog"));
    }
    let context_windows = models
        .iter()
        .filter_map(|name| {
            let limit = entry.models[name].limit.as_ref()?.context?;
            (limit > 0).then(|| (name.clone(), limit))
        })
        .collect();
    Ok(Registered {
        context_windows,
        info: ProviderInfo {
            id: id.into(),
            models,
        },
        account: None,
        refresh: Arc::default(),
    })
}

async fn fetch_catalog() -> io::Result<Vec<u8>> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(io::Error::other)?;
    let mut response = client.get(CATALOG).send().await.map_err(io::Error::other)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "models.dev returned {}",
            response.status()
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
        if bytes.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err(io::Error::other("models.dev catalog exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
struct Credential {
    provider: String,
    secret: Secret,
}

#[derive(Serialize, Deserialize)]
enum Secret {
    ApiKey(String),
    Codex(CodexTokens),
}

impl Secret {
    fn parse(provider: &str, key: Option<String>) -> io::Result<Option<Self>> {
        match (provider, key) {
            (_, None) => Ok(None),
            ("codex", Some(bundle)) => Ok(Some(Self::Codex(CodexTokens::parse(&bundle)?))),
            (_, Some(key)) if key.trim().is_empty() || key.chars().any(char::is_control) => {
                Err(invalid("invalid provider API key"))
            }
            (_, Some(key)) => Ok(Some(Self::ApiKey(key))),
        }
    }
}

trait Vault: Send + Sync {
    fn set(&self, account: &str, secret: &str) -> io::Result<()>;
    fn get(&self, account: &str) -> io::Result<String>;
    fn delete(&self, account: &str) -> io::Result<()>;
}

struct SystemVault;

const SERVICE: &str = "cait.providers";

impl Vault for SystemVault {
    fn set(&self, account: &str, secret: &str) -> io::Result<()> {
        Keychain::new(SERVICE, account)?.set(secret)
    }

    fn get(&self, account: &str) -> io::Result<String> {
        Keychain::new(SERVICE, account)?.get()
    }

    fn delete(&self, account: &str) -> io::Result<()> {
        Keychain::new(SERVICE, account)?.delete()
    }
}

type Providers = BTreeMap<String, Arc<Registered>>;

#[derive(Clone)]
pub(crate) struct Registry {
    path: PathBuf,
    entries: Arc<RwLock<Providers>>,
    writes: Arc<Mutex<()>>,
    vault: Arc<dyn Vault>,
}

impl Registry {
    pub(crate) fn new(dir: &Path) -> io::Result<Self> {
        let path = dir.join("providers.json");
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Providers::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            entries: Arc::new(RwLock::new(entries)),
            writes: Arc::default(),
            vault: Arc::new(SystemVault),
        })
    }

    pub(crate) fn providers(&self) -> io::Result<Vec<ProviderInfo>> {
        let entries = self
            .entries
            .read()
            .map_err(|_| io::Error::other("registry unavailable"))?;
        Ok(entries.values().map(|entry| entry.info.clone()).collect())
    }

    pub(crate) async fn add(&self, registration: ProviderRegistration) -> io::Result<ProviderInfo> {
        let ProviderRegistration { id, api_key } = registration;
        if id.is_empty()
            || id.len() > 128
            || !id.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
        {
            return Err(invalid("invalid provider ID"));
        }
        let secret = Secret::parse(&id, api_key)?;
        let catalog = fetch_catalog().await?;
        let entry = spawn_blocking(move || parse_catalog(&id, &catalog))
            .await
            .map_err(io::Error::other)??;
        self.register(entry, secret).await
    }

    async fn register(
        &self,
        mut entry: Registered,
        secret: Option<Secret>,
    ) -> io::Result<ProviderInfo> {
        let guard = self.writes.clone().lock_owned().await;
        let mut next = self
            .entries
            .read()
            .map_err(|_| io::Error::other("registry unavailable"))?
            .clone();
        let previous = next.remove(&entry.info.id);
        let old_account = previous.as_ref().and_then(|old| old.account.clone());
        if let Some(old) = previous {
            entry.refresh = old.refresh.clone();
            if secret.is_none() {
                entry.account = old.account.clone();
            }
        }
        let refreshing = entry.refresh.clone().lock_owned().await;
        let registry = self.clone();
        spawn_blocking(move || {
            let _locks = (guard, refreshing);
            let info = entry.info.clone();
            if let Some(secret) = secret {
                entry.account = Some(registry.store_credential(&info.id, secret)?);
            }
            let account = entry.account.clone();
            next.insert(info.id.clone(), Arc::new(entry));
            let result = registry.persist(next);
            if account != old_account {
                let obsolete = if result.is_ok() { old_account } else { account };
                if let Some(account) = obsolete {
                    let _ = registry.vault.delete(&account);
                }
            }
            result.map(|_| info)
        })
        .await
        .map_err(io::Error::other)?
    }

    fn store_credential(&self, id: &str, secret: Secret) -> io::Result<String> {
        if id != "codex" && native(id).is_none() {
            return Err(invalid(
                "no native adapter for this provider; use --catalog-only to list models",
            ));
        }
        if (id == "codex") != matches!(secret, Secret::Codex(..)) {
            return Err(invalid(
                "codex requires a Codex sign-in credential and other providers require an API key",
            ));
        }
        let nonce = getrandom::u64()
            .map_err(|_| io::Error::other("could not allocate keychain account"))?;
        let account = format!("{id}-{nonce:016x}");
        let credential = Credential {
            provider: id.to_owned(),
            secret,
        };
        self.vault
            .set(&account, &serde_json::to_string(&credential)?)?;
        Ok(account)
    }

    fn persist(&self, next: Providers) -> io::Result<()> {
        crate::transport::save(&self.path, &next)?;
        *self
            .entries
            .write()
            .map_err(|_| io::Error::other("registry unavailable"))? = next;
        Ok(())
    }

    fn lookup(&self, id: &str) -> io::Result<Option<Arc<Registered>>> {
        Ok(self
            .entries
            .read()
            .map_err(|_| io::Error::other("registry unavailable"))?
            .get(id)
            .cloned())
    }

    pub(crate) fn resolve(&self, provider: &str, model: &str) -> cait_core::Result<Arc<dyn Model>> {
        let Some(entry) = self
            .lookup(provider)
            .map_err(|error| ModelError::provider(provider, error.to_string()))?
        else {
            let inner = crate::transport::resolve(provider, model)?;
            if inner.spec().provider == provider {
                return Ok(inner);
            }
            let mut spec = inner.spec().clone();
            spec.provider = provider.into();
            return Ok(Arc::new(ExactProvider { spec, inner }));
        };
        if provider != "codex" && native(provider).is_none() {
            return Err(ModelError::BadModel {
                model: model.into(),
                message: format!("{provider} is catalog-only; no native adapter is available"),
            });
        }
        if model.contains("::") || !entry.info.models.iter().any(|name| name == model) {
            return Err(ModelError::BadModel {
                model: model.into(),
                message: format!("not registered for {provider}"),
            });
        }
        let mut spec = ModelSpec::new(model, provider);
        spec.context_window = entry.context_windows.get(model).copied();
        Ok(Arc::new(RegisteredModel {
            registry: self.clone(),
            spec,
            refresh: entry.refresh.clone(),
        }))
    }
}

struct ExactProvider {
    spec: ModelSpec,
    inner: Arc<dyn Model>,
}

#[async_trait]
impl Model for ExactProvider {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> cait_core::Result<CompletionStream> {
        self.inner.stream(request).await
    }
}

struct RegisteredModel {
    registry: Registry,
    spec: ModelSpec,
    refresh: Arc<Mutex<()>>,
}

impl RegisteredModel {
    async fn provider(&self) -> io::Result<Provider> {
        if self.spec.provider == "codex" {
            return self.codex_provider().await;
        }
        let _guard = self.refresh.clone().lock_owned().await;
        let id = &self.spec.provider;
        let entry = self
            .registry
            .lookup(id)?
            .ok_or_else(|| invalid("provider is no longer registered"))?;
        let provider =
            native(id).ok_or_else(|| invalid("this catalog provider has no native adapter"))?;
        let Some(account) = entry.account.clone() else {
            return Ok(provider);
        };
        let vault = self.registry.vault.clone();
        let name = account.clone();
        let raw = spawn_blocking(move || vault.get(&name))
            .await
            .map_err(io::Error::other)??;
        let credential: Credential =
            serde_json::from_str(&raw).map_err(|_| invalid("invalid keychain credential"))?;
        if credential.provider != *id {
            return Err(invalid("credential does not match provider endpoint"));
        }
        let key = match credential.secret {
            Secret::ApiKey(key) => key,
            Secret::Codex(_) => return Err(invalid("provider requires an API key credential")),
        };
        Ok(provider.with_key(key))
    }

    async fn codex_provider(&self) -> io::Result<Provider> {
        let _guard = self.refresh.clone().lock_owned().await;
        let id = &self.spec.provider;
        let entry = self
            .registry
            .lookup(id)?
            .ok_or_else(|| invalid("provider is no longer registered"))?;
        let account = entry.account.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "codex is not signed in; run `cait provider add codex`",
            )
        })?;
        let vault = self.registry.vault.clone();
        let name = account.clone();
        let raw = spawn_blocking(move || vault.get(&name))
            .await
            .map_err(io::Error::other)??;
        let credential: Credential =
            serde_json::from_str(&raw).map_err(|_| invalid("invalid keychain credential"))?;
        if credential.provider != *id {
            return Err(invalid("credential does not match provider endpoint"));
        }
        let Secret::Codex(mut tokens) = credential.secret else {
            return Err(invalid("codex requires a Codex sign-in credential"));
        };
        let refreshed = tokens.refresh_if_needed().await?;
        let key = tokens.access_token().to_owned();
        let account_id = tokens.account_id().to_owned();
        if refreshed {
            let updated = Credential {
                provider: credential.provider,
                secret: Secret::Codex(tokens),
            };
            let value = serde_json::to_string(&updated)?;
            let vault = self.registry.vault.clone();
            spawn_blocking(move || vault.set(&account, &value))
                .await
                .map_err(io::Error::other)??;
        }
        Ok(Provider::codex()
            .with_key(key)
            .with_header("chatgpt-account-id", account_id))
    }
}

#[async_trait]
impl Model for RegisteredModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> cait_core::Result<CompletionStream> {
        let provider = self
            .provider()
            .await
            .map_err(|error| ModelError::provider(&self.spec.provider, error.to_string()))?;
        GenaiModel::new(provider, &self.spec.name)?
            .stream(request)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    const FIXTURE: &[u8] = br#"{
        "openrouter": {
            "api": "https://untrusted.invalid/",
            "env": ["UNRELATED_SECRET"],
            "models": {"z/model:free": {}, "a/model": {"limit":{"context":8192}}, "genai_1::unsafe": {}}
        },
        "unknown-provider": {
            "npm": "@ai-sdk/openai-compatible",
            "api": "https://untrusted.invalid/",
            "models": {"model": {}}
        },
        "openai": {"models": {"a": {"limit": {"context": 4096}}}},
        "empty": {"models": {}}
    }"#;

    #[derive(Default)]
    struct FakeVault(StdMutex<BTreeMap<String, String>>);

    impl Vault for FakeVault {
        fn set(&self, account: &str, secret: &str) -> io::Result<()> {
            self.0.lock().unwrap().insert(account.into(), secret.into());
            Ok(())
        }

        fn get(&self, account: &str) -> io::Result<String> {
            self.0
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .ok_or_else(|| io::Error::other("keychain locked"))
        }

        fn delete(&self, account: &str) -> io::Result<()> {
            self.0.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn registry(dir: &Path, vault: Arc<FakeVault>) -> Registry {
        Registry {
            vault,
            ..Registry::new(dir).unwrap()
        }
    }

    fn entry(id: &str) -> Registered {
        parse_catalog(id, FIXTURE).unwrap()
    }

    #[test]
    fn only_exact_catalog_ids_and_non_routing_model_names_are_imported() {
        assert_eq!(entry("openrouter").context_windows["a/model"], 8192);
        assert_eq!(entry("openrouter").info.models, ["a/model", "z/model:free"]);
        let codex = entry("codex");
        assert_eq!(codex.info.id, "codex");
        assert_eq!(codex.info.models, ["a"]);
        assert_eq!(codex.context_windows["a"], 4096);
        for id in ["open-router", "OpenRouter", "empty", "not-listed"] {
            assert!(parse_catalog(id, FIXTURE).is_err());
        }
        assert!(parse_catalog("openrouter", b"corrupt").is_err());
        assert!(native("genai_1").is_none());
    }

    #[tokio::test]
    async fn catalog_refresh_does_not_erase_or_disclose_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let first = registry(dir.path(), vault.clone());
        first
            .register(
                entry("openrouter"),
                Some(Secret::ApiKey("fake-api-secret".into())),
            )
            .await
            .unwrap();
        let previous = first
            .lookup("openrouter")
            .unwrap()
            .unwrap()
            .account
            .clone()
            .unwrap();
        let info = first.register(entry("openrouter"), None).await.unwrap();
        let metadata = fs::read_to_string(&first.path).unwrap();
        for private in ["fake-api-secret", "untrusted.invalid", "UNRELATED_SECRET"] {
            assert!(!metadata.contains(private));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&first.path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let reopened = registry(dir.path(), vault.clone());
        assert_eq!(reopened.providers().unwrap(), vec![info]);
        assert_eq!(
            reopened
                .lookup("openrouter")
                .unwrap()
                .unwrap()
                .account
                .as_ref(),
            Some(&previous)
        );
        assert!(vault.get(&previous).unwrap().contains("fake-api-secret"));
        let model = reopened.resolve("openrouter", "z/model:free").unwrap();
        assert_eq!(model.spec().provider, "openrouter");
        assert_eq!(model.spec().name, "z/model:free");
        assert!(reopened.resolve("openrouter", "unknown").is_err());
        vault.delete(&previous).unwrap();
        let Err(error) = model.stream(&CompletionRequest::user("offline")).await else {
            panic!("expected missing keychain error")
        };
        assert!(error.to_string().contains("keychain locked"));
    }

    fn codex_bundle(access: &str, refresh: &str, account: &str) -> String {
        serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_at": 4_000_000_000u64,
            "account_id": account,
        })
        .to_string()
    }

    #[tokio::test]
    async fn codex_bundle_stays_in_keychain_and_credentials_are_replaced_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        let secret = Secret::parse(
            "codex",
            Some(codex_bundle(
                "sample-access",
                "sample-refresh",
                "sample-account",
            )),
        )
        .unwrap();
        registry.register(entry("codex"), secret).await.unwrap();
        let previous = registry
            .lookup("codex")
            .unwrap()
            .unwrap()
            .account
            .clone()
            .unwrap();
        let metadata = fs::read_to_string(&registry.path).unwrap();
        for value in ["sample-access", "sample-refresh", "sample-account"] {
            assert!(!metadata.contains(value));
            assert!(vault.get(&previous).unwrap().contains(value));
        }
        let mut bad_path = registry.clone();
        bad_path.path = dir.path().join("missing").join("providers.json");
        assert!(
            bad_path
                .register(
                    entry("codex"),
                    Secret::parse("codex", Some(codex_bundle("failed", "failed", "failed")),)
                        .unwrap(),
                )
                .await
                .is_err()
        );
        assert_eq!(vault.0.lock().unwrap().len(), 1);
        assert!(vault.get(&previous).is_ok());
        registry
            .register(
                entry("codex"),
                Secret::parse(
                    "codex",
                    Some(codex_bundle("replacement", "replacement", "replacement")),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(vault.get(&previous).is_err());
        assert_eq!(vault.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn codex_resolves_only_registered_models_and_requires_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        assert!(registry.resolve("codex", "a").is_err());
        registry.register(entry("codex"), None).await.unwrap();
        let model = registry.resolve("codex", "a").unwrap();
        assert_eq!(model.spec().provider, "codex");
        assert_eq!(model.spec().name, "a");
        assert!(registry.resolve("codex", "unknown").is_err());
        let Err(error) = model.stream(&CompletionRequest::user("offline")).await else {
            panic!("expected sign-in error");
        };
        assert!(error.to_string().contains("not signed in"));
        assert!(registry.providers().unwrap()[0].models == ["a"]);
        assert!(Secret::parse("codex", Some("raw-api-key".into())).is_err());
    }

    #[tokio::test]
    async fn catalog_cannot_supply_an_endpoint_for_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(FakeVault::default());
        let registry = registry(dir.path(), vault.clone());
        assert!(
            registry
                .register(
                    entry("unknown-provider"),
                    Some(Secret::ApiKey("fake-api-secret".into()))
                )
                .await
                .is_err()
        );
        assert!(vault.0.lock().unwrap().is_empty());
        assert!(registry.providers().unwrap().is_empty());
        registry
            .register(entry("unknown-provider"), None)
            .await
            .unwrap();
        assert!(registry.resolve("unknown-provider", "model").is_err());
        assert_eq!(
            registry
                .resolve("openrouter", "a/model")
                .unwrap()
                .spec()
                .provider,
            "openrouter"
        );
    }

    #[tokio::test]
    async fn concurrent_registrations_both_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path()).unwrap();
        let (first, second) = tokio::join!(
            registry.register(entry("openrouter"), None),
            registry.register(entry("openai"), None),
        );
        let reopened = Registry::new(dir.path()).unwrap();
        assert_eq!(
            reopened.providers().unwrap(),
            vec![second.unwrap(), first.unwrap()]
        );
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path()).unwrap();
        for (id, key) in [
            ("../x", "example"),
            ("openai", ""),
            ("openai", "line\nbreak"),
            ("codex", "not-a-token-bundle"),
        ] {
            let request = ProviderRegistration {
                id: id.into(),
                api_key: Some(key.into()),
            };
            assert_eq!(
                registry.add(request).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(registry.providers().unwrap().is_empty());
    }
}
