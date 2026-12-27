//! Process-wide pool of guarded LLM clients keyed by config entry name.
//!
//! Built once at startup from `BayboConfig.llm` and held on `ManagerGraph`
//! so per-actor consumers can resolve a specific entry by name at turn
//! dispatch time. `resolve(None)` returns the default entry;
//! `resolve(Some(name))` returns that entry if present, otherwise the
//! default with a `warn!` (stranded reference).
//!
//! Subagent profiles use `model_tiers` (Lite / Balanced / Deep → entry name)
//! when a call leaves model selection open. Unmapped tiers fall through
//! to the pool default.
//!
//! [`LlmClientPool::resolve_lite`] resolves the agent's **auxiliary**
//! model — the Bash risk judges, WebFetch's page summary, and title
//! generation — through a three-step cascade documented on that method.

use std::collections::HashMap;
use std::sync::Arc;

use baybo_llm::BillableLlm;
use baybo_llm::effort::ReasoningEffort;
use baybo_model::spawn_protocol::SubagentModelOptions;
use baybo_model::{LlmEntryName, LlmPin, ModelTier};
use tracing::warn;

/// Process-wide, hot-swappable handle to the [`LlmClientPool`]. A config
/// reload swaps the inner `Arc<LlmClientPool>` under the write lock;
/// readers (each `AgentLoop` at turn start, the router's tier
/// resolution, the gateway's `GET /v1/llm`) clone the current `Arc` and
/// use it for that turn/request. A plain `RwLock<Arc<_>>` rather than a
/// lock-free `ArcSwap` because reads happen per-turn / per-request,
/// never per-token. See `docs/config-hot-reload.md`.
pub type LlmPoolHandle = Arc<parking_lot::RwLock<Arc<LlmClientPool>>>;

/// Everything [`LlmClientPool::from_config`] needs. A struct rather than
/// a positional argument list because three of the six fields are
/// same-typed maps — at a call site their order is invisible.
pub struct LlmPoolConfig {
    /// Entry → its default-model client.
    pub clients: HashMap<LlmEntryName, Arc<BillableLlm>>,
    /// (entry, model id) → client, for the entry's non-default models.
    pub overrides: HashMap<(LlmEntryName, String), Arc<BillableLlm>>,
    /// Entry → the model ids a session may pin it to.
    pub entry_models: HashMap<LlmEntryName, Vec<String>>,
    /// Entry → its `lite_model` client, for entries that declare one.
    pub lite: HashMap<LlmEntryName, Arc<BillableLlm>>,
    /// `default-llm`; must be a key of `clients`.
    pub default_name: LlmEntryName,
    /// `agent.model_tiers`; every value must be a key of `clients`.
    pub tier_map: HashMap<ModelTier, LlmEntryName>,
}

pub struct LlmClientPool {
    /// Entry → its DEFAULT-model client.
    clients: HashMap<LlmEntryName, Arc<BillableLlm>>,
    /// (entry, model id) → client, for models other than the entry's
    /// default. Pre-built at boot/reload from `model_list`.
    overrides: HashMap<(LlmEntryName, String), Arc<BillableLlm>>,
    /// Entry → every model id it can serve (`[default] + model_list` that
    /// actually built a client). The pinnable set for validation.
    /// Deliberately excludes `lite_model`: the lite client is what the
    /// runtime picks for itself, not something a user pins. An operator
    /// who wants it in the picker lists it in `model_list` too, and it is
    /// then built once and serves both roles.
    entry_models: HashMap<LlmEntryName, Vec<String>>,
    /// Entry → its `lite_model` client, absent when the entry declares
    /// none. Kept out of `clients` / `overrides`, which both feed pinning.
    lite: HashMap<LlmEntryName, Arc<BillableLlm>>,
    default_name: LlmEntryName,
    default_client: Arc<BillableLlm>,
    tier_map: HashMap<ModelTier, LlmEntryName>,
}

impl LlmClientPool {
    pub fn new(
        clients: HashMap<LlmEntryName, Arc<BillableLlm>>,
        default_name: LlmEntryName,
    ) -> Result<Self, String> {
        Self::with_tier_map(clients, default_name, HashMap::new())
    }

    /// Construct a pool with a tier→entry-name lookup but NO extra
    /// models — each entry serves only its default model, and none has a
    /// lite client. `entry_models` is derived from each client's own
    /// `model_info().id`.
    pub fn with_tier_map(
        clients: HashMap<LlmEntryName, Arc<BillableLlm>>,
        default_name: LlmEntryName,
        tier_map: HashMap<ModelTier, LlmEntryName>,
    ) -> Result<Self, String> {
        let entry_models = clients
            .iter()
            .map(|(name, client)| (name.clone(), vec![client.model_info().id.clone()]))
            .collect();
        Self::from_config(LlmPoolConfig {
            clients,
            overrides: HashMap::new(),
            entry_models,
            lite: HashMap::new(),
            default_name,
            tier_map,
        })
    }

    /// The full constructor. Each value in `tier_map` must already exist
    /// in `clients` — a stranded reference would surface as a
    /// default-fallback every spawn, which is hard to diagnose at
    /// runtime, so we reject it at boot.
    pub fn from_config(config: LlmPoolConfig) -> Result<Self, String> {
        let LlmPoolConfig {
            clients,
            overrides,
            entry_models,
            lite,
            default_name,
            tier_map,
        } = config;
        let default_client = clients.get(&default_name).cloned().ok_or_else(|| {
            format!(
                "default-llm {default_name:?} not present in client pool; configured entries: [{}]",
                entry_names_csv(&clients)
            )
        })?;
        for (tier, target) in &tier_map {
            if !clients.contains_key(target) {
                return Err(format!(
                    "model_tiers[{tier}] points at unknown llm entry {target:?}; configured entries: [{}]",
                    entry_names_csv(&clients)
                ));
            }
        }
        Ok(Self {
            clients,
            overrides,
            entry_models,
            lite,
            default_name,
            default_client,
            tier_map,
        })
    }

    /// Look up the entry name bound to a `ModelTier`. Returns `None`
    /// when the tier is unmapped — callers (typically the subagent
    /// router) treat that as "fall back to pool default".
    pub fn resolve_tier(&self, tier: ModelTier) -> Option<LlmEntryName> {
        self.tier_map.get(&tier).cloned()
    }

    pub fn default_client(&self) -> Arc<BillableLlm> {
        self.default_client.clone()
    }

    pub fn entry_names(&self) -> Vec<LlmEntryName> {
        self.clients.keys().cloned().collect()
    }

    /// The default model and successfully built candidates for this entry.
    pub fn entry_model_ids(&self, name: &LlmEntryName) -> Option<&[String]> {
        self.entry_models.get(name).map(Vec::as_slice)
    }

    fn offers(&self, entry: &LlmEntryName, model: &str) -> bool {
        self.entry_model_ids(entry)
            .is_some_and(|ids| ids.iter().any(|id| id == model))
    }

    /// Reject invalid new pins before `resolve` can apply the recovery
    /// fallback intended for previously valid pins stranded by a reload.
    pub fn validate_pin(
        &self,
        entry: Option<LlmEntryName>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<LlmPin, String> {
        if let Some(name) = &entry
            && !self.clients.contains_key(name)
        {
            return Err(format!("unknown LLM entry {name:?}"));
        }
        let model = model.map(str::trim).filter(|s| !s.is_empty());
        if let Some(id) = model {
            let Some(name) = &entry else {
                return Err("model pick requires an llm entry".into());
            };
            if !self.offers(name, id) {
                return Err(format!(
                    "model {id:?} is not a configured model of LLM entry {name:?}"
                ));
            }
        }
        let effort = effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|level| {
                ReasoningEffort::parse(level)
                    .map(|rung| rung.to_string())
                    .ok_or_else(|| {
                        let levels = ReasoningEffort::ALL.map(ReasoningEffort::as_str).join(", ");
                        format!("unknown reasoning_effort {level:?}; expected one of {levels}")
                    })
            })
            .transpose()?;
        Ok(LlmPin {
            entry,
            model: model.map(str::to_owned),
            effort,
        })
    }

    pub(crate) fn subagent_pin(
        &self,
        llm: Option<&LlmEntryName>,
        provider: Option<&str>,
        profile_tier: Option<ModelTier>,
        options: &SubagentModelOptions,
    ) -> Result<LlmPin, String> {
        let model = options.model.as_deref();
        let entry = if let Some(name) = llm {
            Some(name.clone())
        } else if provider.is_some() || model.is_some() {
            let mut matches = self.clients.iter().filter(|(name, client)| {
                provider.is_none_or(|p| client.model_info().provider == p)
                    && model.is_none_or(|id| self.offers(name, id))
            });
            let Some((name, _)) = matches.next() else {
                return Err(
                    "no configured LLM entry matches the requested provider or model".into(),
                );
            };
            if matches.next().is_some() {
                return Err(
                    "multiple LLM entries match. Specify the exact llm entry instead.".into(),
                );
            }
            Some(name.clone())
        } else {
            profile_tier.and_then(|tier| self.resolve_tier(tier))
        };
        self.validate_pin(entry, model, options.reasoning_effort.as_deref())
    }

    /// Context window of whichever configured client serves `model_id`,
    /// searched across every role a model can hold (entry default, pinned
    /// override, lite).
    ///
    /// `None` is an ordinary answer, not an error: the trace outlives the
    /// config, so a span can name a model this process no longer builds a
    /// client for. Callers show what they know instead of guessing a window.
    pub fn context_window_for_model(&self, model_id: &str) -> Option<usize> {
        self.client_for_model(model_id)
            .map(|client| client.model_info().context_window)
    }

    /// Whether the client serving `model_id` sends it audio or only the
    /// stub — what a span on that model was really sent. `None` when no
    /// configured client serves the model any more.
    pub fn audio_delivery_for_model(&self, model_id: &str) -> Option<baybo_llm::AudioDelivery> {
        self.client_for_model(model_id)
            .map(|client| client.audio_delivery())
    }

    fn client_for_model(&self, model_id: &str) -> Option<&Arc<BillableLlm>> {
        self.clients
            .values()
            .chain(self.overrides.values())
            .chain(self.lite.values())
            .find(|client| client.model_info().id == model_id)
    }

    /// Resolve a session's pin to a client. `name` picks the entry (`None` =
    /// default-llm, stranded name → default with a warn). `model` picks the
    /// model WITHIN that entry: `None` or the entry's default model returns
    /// the entry's default client; a configured candidate returns its
    /// pre-built client; a stranded model degrades to the entry default with
    /// a warn. The returned name is always the ENTRY name (the pin's
    /// identity), never the model.
    pub(crate) fn resolve(
        &self,
        name: Option<&LlmEntryName>,
        model: Option<&str>,
    ) -> (Arc<BillableLlm>, LlmEntryName) {
        let (base, entry_name) = match name {
            None => (self.default_client(), self.default_name.clone()),
            Some(requested) => match self.clients.get(requested) {
                Some(client) => (client.clone(), requested.clone()),
                None => {
                    warn!(
                        requested = %requested,
                        default = %self.default_name,
                        "llm entry not found in pool, falling back to default-llm"
                    );
                    (self.default_client(), self.default_name.clone())
                }
            },
        };
        let Some(model) = model else {
            return (base, entry_name);
        };
        // The entry's default model resolves to the base client already.
        if base.model_info().id == model {
            return (base, entry_name);
        }
        match self.overrides.get(&(entry_name.clone(), model.to_string())) {
            Some(client) => (client.clone(), entry_name),
            None => {
                warn!(
                    entry = %entry_name,
                    model = %model,
                    "pinned model is not a configured model of the entry, falling back to the entry's default model"
                );
                (base, entry_name)
            }
        }
    }

    /// Resolve the client for the agent's **auxiliary** calls — the Bash
    /// risk judges, WebFetch's page summary, title generation. `name` /
    /// `model` are the session's own pin, exactly as passed to
    /// [`Self::resolve`].
    ///
    /// Three steps, most specific first:
    ///
    /// 1. the resolved entry's own `lite_model` (same provider, same
    ///    credentials, so nothing the user typed changes hands);
    /// 2. otherwise `model_tiers[Lite]`, that entry's **default** model —
    ///    no second hop into *its* `lite_model`, because two levels of
    ///    indirection are not debuggable from a config file;
    /// 3. otherwise the session's own client, i.e. today's behaviour.
    ///
    /// Never `Option`: the judges are fail-closed (`judge.rs` maps a
    /// missing LLM to an approval prompt), so an unconfigured deployment
    /// returning "no lite" would silently turn `permission = auto` from
    /// "judge every destructive command" into "prompt on every
    /// destructive command". Owning the terminal fallback here is what
    /// stops a call site from forgetting it.
    pub(crate) fn resolve_lite(
        &self,
        name: Option<&LlmEntryName>,
        model: Option<&str>,
    ) -> (Arc<BillableLlm>, LlmEntryName) {
        let (session_client, entry_name) = self.resolve(name, model);
        if let Some(client) = self.lite.get(&entry_name) {
            return (client.clone(), entry_name);
        }
        if let Some(tier_entry) = self.tier_map.get(&ModelTier::Lite)
            && let Some(client) = self.clients.get(tier_entry)
        {
            return (client.clone(), tier_entry.clone());
        }
        (session_client, entry_name)
    }
}

fn entry_names_csv(clients: &HashMap<LlmEntryName, Arc<BillableLlm>>) -> String {
    clients
        .keys()
        .map(LlmEntryName::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_llm::test_support::StubLlm;
    use baybo_llm::{LlmCompletion, ModelInfo, ModelPricing};
    use std::sync::Arc;

    fn stub_with_id(id: &str) -> Arc<BillableLlm> {
        let info = ModelInfo {
            id: id.to_string(),
            provider: "stub".into(),
            context_window: 100_000,
            supports_tools: false,
            supports_vision: false,
            pricing: ModelPricing::default(),
        };
        let stub = Arc::new(StubLlm::new().with_model_info(info));
        BillableLlm::passthrough(stub as Arc<dyn LlmCompletion>)
    }

    fn fixture() -> LlmClientPool {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("model-primary"));
        clients.insert(LlmEntryName::from("fast"), stub_with_id("model-fast"));
        LlmClientPool::new(clients, LlmEntryName::from("primary")).unwrap()
    }

    #[test]
    fn new_rejects_missing_default() {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("a"), stub_with_id("a"));
        match LlmClientPool::new(clients, LlmEntryName::from("missing")) {
            Ok(_) => panic!("expected error"),
            Err(msg) => assert!(msg.contains("missing"), "unexpected error message: {msg}"),
        }
    }

    /// A pool with one entry `primary` (default model `model-primary`) that
    /// also offers a candidate model `model-alt`.
    fn candidate_fixture() -> LlmClientPool {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("model-primary"));
        let mut overrides = HashMap::new();
        overrides.insert(
            (LlmEntryName::from("primary"), "model-alt".to_string()),
            stub_with_id("model-alt"),
        );
        let mut entry_models = HashMap::new();
        entry_models.insert(
            LlmEntryName::from("primary"),
            vec!["model-primary".to_string(), "model-alt".to_string()],
        );
        LlmClientPool::from_config(LlmPoolConfig {
            clients,
            overrides,
            entry_models,
            lite: HashMap::new(),
            default_name: LlmEntryName::from("primary"),
            tier_map: HashMap::new(),
        })
        .unwrap()
    }

    #[test]
    fn resolve_none_returns_default() {
        let pool = fixture();
        let (client, name) = pool.resolve(None, None);
        assert_eq!(name, "primary");
        assert_eq!(client.model_info().id, "model-primary");
    }

    #[test]
    fn resolve_known_returns_match() {
        let pool = fixture();
        let (client, name) = pool.resolve(Some(&LlmEntryName::from("fast")), None);
        assert_eq!(name, "fast");
        assert_eq!(client.model_info().id, "model-fast");
    }

    #[test]
    fn resolve_unknown_falls_back_to_default() {
        let pool = fixture();
        let (client, name) = pool.resolve(Some(&LlmEntryName::from("ghost")), None);
        assert_eq!(name, "primary");
        assert_eq!(client.model_info().id, "model-primary");
    }

    #[test]
    fn resolve_candidate_model_returns_override_client() {
        let pool = candidate_fixture();
        let (client, name) = pool.resolve(Some(&LlmEntryName::from("primary")), Some("model-alt"));
        assert_eq!(name, "primary", "the pin identity stays the entry name");
        assert_eq!(client.model_info().id, "model-alt");
    }

    #[test]
    fn resolve_default_model_by_name_returns_base_client() {
        let pool = candidate_fixture();
        // Explicitly asking for the entry's default model is the base client,
        // not an override lookup.
        let (client, _) = pool.resolve(Some(&LlmEntryName::from("primary")), Some("model-primary"));
        assert_eq!(client.model_info().id, "model-primary");
    }

    #[test]
    fn resolve_stranded_model_falls_back_to_entry_default() {
        let pool = candidate_fixture();
        let (client, name) =
            pool.resolve(Some(&LlmEntryName::from("primary")), Some("ghost-model"));
        assert_eq!(name, "primary");
        assert_eq!(client.model_info().id, "model-primary");
    }

    #[test]
    fn entry_model_ids_lists_default_plus_candidates() {
        let pool = candidate_fixture();
        let ids = pool
            .entry_model_ids(&LlmEntryName::from("primary"))
            .unwrap();
        assert_eq!(ids, ["model-primary", "model-alt"]);
        assert!(pool.entry_model_ids(&LlmEntryName::from("ghost")).is_none());
    }

    #[test]
    fn default_client_matches_resolve_none() {
        let pool = fixture();
        let direct = pool.default_client();
        let (resolved, _) = pool.resolve(None, None);
        assert!(Arc::ptr_eq(&direct, &resolved));
    }

    #[test]
    fn resolve_is_arc_stable_across_calls() {
        // The per-turn reload check (`AgentLoop::refresh_active_llm`)
        // relies on `resolve` returning the same `Arc` when the pool is
        // unchanged, so an unchanged pool never triggers a needless
        // rebind. A pool swap produces fresh `Arc`s, which is what makes
        // the pointer-identity check fire.
        let pool = fixture();
        let (a, _) = pool.resolve(None, None);
        let (b, _) = pool.resolve(None, None);
        assert!(Arc::ptr_eq(&a, &b));
        let (c, _) = pool.resolve(Some(&LlmEntryName::from("fast")), None);
        let (d, _) = pool.resolve(Some(&LlmEntryName::from("fast")), None);
        assert!(Arc::ptr_eq(&c, &d));
    }

    #[test]
    fn resolve_tier_returns_mapped_entry() {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("model-primary"));
        clients.insert(LlmEntryName::from("fast"), stub_with_id("model-fast"));
        let mut tiers = HashMap::new();
        tiers.insert(ModelTier::Lite, LlmEntryName::from("fast"));
        let pool =
            LlmClientPool::with_tier_map(clients, LlmEntryName::from("primary"), tiers).unwrap();
        assert_eq!(
            pool.resolve_tier(ModelTier::Lite),
            Some(LlmEntryName::from("fast"))
        );
        assert!(pool.resolve_tier(ModelTier::Deep).is_none());
    }

    /// A pool where `primary` declares its own lite model and a separate
    /// `cheap` entry is wired to the Lite tier — enough to exercise every
    /// step of the cascade against each other.
    fn lite_fixture(with_entry_lite: bool, with_tier: bool) -> LlmClientPool {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("model-primary"));
        clients.insert(LlmEntryName::from("cheap"), stub_with_id("model-cheap"));
        let mut overrides = HashMap::new();
        overrides.insert(
            (LlmEntryName::from("primary"), "model-alt".to_string()),
            stub_with_id("model-alt"),
        );
        let mut entry_models = HashMap::new();
        entry_models.insert(
            LlmEntryName::from("primary"),
            vec!["model-primary".to_string(), "model-alt".to_string()],
        );
        entry_models.insert(LlmEntryName::from("cheap"), vec!["model-cheap".to_string()]);
        let mut lite = HashMap::new();
        if with_entry_lite {
            lite.insert(LlmEntryName::from("primary"), stub_with_id("model-lite"));
        }
        let mut tier_map = HashMap::new();
        if with_tier {
            tier_map.insert(ModelTier::Lite, LlmEntryName::from("cheap"));
        }
        LlmClientPool::from_config(LlmPoolConfig {
            clients,
            overrides,
            entry_models,
            lite,
            default_name: LlmEntryName::from("primary"),
            tier_map,
        })
        .unwrap()
    }

    #[test]
    fn explicit_subagent_selection_overrides_the_profile_and_carries_the_whole_pin() {
        let pool = lite_fixture(false, true);
        let options = SubagentModelOptions {
            model: Some("model-alt".into()),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let entry = LlmEntryName::from("primary");
        let pin = pool
            .subagent_pin(Some(&entry), None, Some(ModelTier::Lite), &options)
            .unwrap();
        assert_eq!(pin.entry, Some(entry));
        assert_eq!(pin.effort.as_deref(), Some("high"));
        let (client, _) = pool.resolve(pin.entry.as_ref(), pin.model.as_deref());
        assert_eq!(client.model_info().id, "model-alt");
        assert_eq!(
            pool.subagent_pin(None, Some("stub"), Some(ModelTier::Lite), &options)
                .unwrap(),
            pin
        );
        assert_eq!(pool.subagent_pin(None, None, None, &options).unwrap(), pin);
        assert_eq!(
            pool.subagent_pin(None, None, Some(ModelTier::Lite), &options)
                .unwrap(),
            pin
        );
        assert!(
            pool.subagent_pin(Some(&"cheap".into()), None, None, &options)
                .is_err()
        );
    }

    #[test]
    fn a_model_id_must_match_one_entry_even_when_the_profile_has_a_default() {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("work"), stub_with_id("shared"));
        clients.insert(LlmEntryName::from("home"), stub_with_id("shared"));
        let pool = LlmClientPool::with_tier_map(
            clients,
            "work".into(),
            HashMap::from([(ModelTier::Lite, "home".into())]),
        )
        .unwrap();
        let mut options = SubagentModelOptions {
            model: Some("shared".into()),
            ..Default::default()
        };
        let err = pool
            .subagent_pin(None, None, Some(ModelTier::Lite), &options)
            .unwrap_err();
        assert!(err.contains("multiple") && err.contains("llm"), "{err}");
        let work = LlmEntryName::from("work");
        assert_eq!(
            pool.subagent_pin(Some(&work), None, None, &options)
                .unwrap()
                .entry,
            Some(work)
        );
        options.model = Some("missing".into());
        assert!(
            pool.subagent_pin(None, None, Some(ModelTier::Lite), &options)
                .is_err()
        );
    }

    #[test]
    fn subagent_selection_rejects_unknown_or_ambiguous_entries_and_preserves_defaults() {
        let pool = lite_fixture(false, true);
        let empty = SubagentModelOptions::default();
        for tier in [None, Some(ModelTier::Deep)] {
            assert!(
                pool.subagent_pin(None, None, tier, &empty)
                    .unwrap()
                    .is_unpinned()
            );
        }
        let effort_only = SubagentModelOptions {
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let pin = pool
            .subagent_pin(None, None, Some(ModelTier::Lite), &effort_only)
            .unwrap();
        assert_eq!(pin.entry.unwrap(), "cheap");
        assert_eq!(pin.effort.as_deref(), Some("low"));
        let err = pool
            .subagent_pin(None, Some("stub"), None, &empty)
            .unwrap_err();
        assert!(err.contains("multiple") && err.contains("llm"), "{err}");
        assert!(
            pool.subagent_pin(None, Some("missing"), None, &empty)
                .is_err()
        );
        assert!(
            pool.subagent_pin(Some(&"missing".into()), None, None, &empty)
                .is_err()
        );
    }

    #[test]
    fn resolve_lite_prefers_the_entrys_own_lite_model() {
        let pool = lite_fixture(true, true);
        let (client, name) = pool.resolve_lite(None, None);
        assert_eq!(client.model_info().id, "model-lite");
        assert_eq!(name, "primary", "a per-entry lite stays inside its entry");
    }

    #[test]
    fn resolve_lite_falls_back_to_the_lite_tier_entry() {
        let pool = lite_fixture(false, true);
        let (client, name) = pool.resolve_lite(None, None);
        assert_eq!(client.model_info().id, "model-cheap");
        assert_eq!(name, "cheap", "the tier hop changes the entry identity");
    }

    /// Terminal fallback. Returning "no lite" here would flip
    /// `permission = auto` from judging to prompting on every
    /// destructive command, so it must be the session's own client.
    #[test]
    fn resolve_lite_falls_back_to_the_session_client() {
        let pool = lite_fixture(false, false);
        let (client, name) = pool.resolve_lite(None, None);
        assert_eq!(client.model_info().id, "model-primary");
        assert_eq!(name, "primary");
    }

    /// The fallback follows the session's MODEL pin, not just its entry:
    /// a session on a non-default model keeps that model for aux calls.
    #[test]
    fn resolve_lite_fallback_honours_a_pinned_non_default_model() {
        let pool = lite_fixture(false, false);
        let (client, _) =
            pool.resolve_lite(Some(&LlmEntryName::from("primary")), Some("model-alt"));
        assert_eq!(client.model_info().id, "model-alt");
    }

    /// The entry-level lite outranks the tier even when both are set —
    /// otherwise configuring `lite_model` would have no effect.
    #[test]
    fn entry_lite_outranks_the_tier() {
        let with_both = lite_fixture(true, true);
        assert_eq!(
            with_both.resolve_lite(None, None).0.model_info().id,
            "model-lite"
        );
    }

    /// The tier hop takes the target entry's DEFAULT model. Chasing that
    /// entry's own `lite_model` would be a second level of indirection
    /// no one can follow from a config file.
    #[test]
    fn the_tier_hop_does_not_chase_a_second_lite_model() {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("model-primary"));
        clients.insert(LlmEntryName::from("cheap"), stub_with_id("model-cheap"));
        let mut lite = HashMap::new();
        // `cheap` declares a lite of its own; the hop must ignore it.
        lite.insert(LlmEntryName::from("cheap"), stub_with_id("model-cheaper"));
        let mut tier_map = HashMap::new();
        tier_map.insert(ModelTier::Lite, LlmEntryName::from("cheap"));
        let pool = LlmClientPool::from_config(LlmPoolConfig {
            clients,
            overrides: HashMap::new(),
            entry_models: HashMap::new(),
            lite,
            default_name: LlmEntryName::from("primary"),
            tier_map,
        })
        .unwrap();
        assert_eq!(
            pool.resolve_lite(None, None).0.model_info().id,
            "model-cheap"
        );
    }

    /// A lite model is the runtime's own pick, never a pinnable one.
    #[test]
    fn lite_models_are_not_pinnable() {
        let pool = lite_fixture(true, true);
        let ids = pool
            .entry_model_ids(&LlmEntryName::from("primary"))
            .expect("entry present");
        assert_eq!(ids, ["model-primary", "model-alt"]);
        assert!(!ids.iter().any(|m| m == "model-lite"));
    }

    #[test]
    fn with_tier_map_rejects_stranded_reference() {
        let mut clients = HashMap::new();
        clients.insert(LlmEntryName::from("primary"), stub_with_id("primary"));
        let mut tiers = HashMap::new();
        tiers.insert(ModelTier::Deep, LlmEntryName::from("missing"));
        let err = match LlmClientPool::with_tier_map(clients, LlmEntryName::from("primary"), tiers)
        {
            Ok(_) => panic!("stranded tier reference must be rejected at boot"),
            Err(msg) => msg,
        };
        assert!(err.contains("missing"));
    }
}
