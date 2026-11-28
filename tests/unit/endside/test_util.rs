/// Restores one env var on drop (also on panic). Bind to a named local
/// (`let _key = …`): `let _ = …` drops it immediately.
pub(crate) struct EnvRestore {
    key: String,
    previous: Option<std::ffi::OsString>,
}

impl EnvRestore {
    pub(crate) fn set(key: &str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value.as_ref());
        Self {
            key: key.to_string(),
            previous,
        }
    }

    pub(crate) fn unset(key: &str) -> Self {
        let previous = std::env::var_os(key);
        std::env::remove_var(key);
        Self {
            key: key.to_string(),
            previous,
        }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(&self.key, value),
            None => std::env::remove_var(&self.key),
        }
    }
}

pub(crate) fn models_entry(
    provider: &str,
    model: &str,
    api_key_env: Option<&str>,
    api_base: Option<&str>,
) -> xiaoo_api::llm::LlmModelEntry {
    xiaoo_api::llm::LlmModelEntry {
        provider: provider.to_string(),
        model: model.to_string(),
        api_key_env: api_key_env.map(str::to_string),
        api_base: api_base.map(str::to_string),
        request_headers: Default::default(),
    }
}
