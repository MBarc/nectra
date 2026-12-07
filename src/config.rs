use crate::cli::Mode;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

const DEFAULT_CONFIG: &str = include_str!("../config/nectra.toml");

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub command: String,
    #[serde(default)]
    pub extra_args: Vec<String>,
}
// Every section takes defaults for the keys it leaves out, so a hand-written
// `[routing]` with one setting is enough.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct RoutingConfig {
    pub confidence_margin: f32,
    pub default_mode: Mode,
    /// Continue the provider's own session when the same model answers again.
    #[serde(default = "enabled")]
    pub resume_sessions: bool,
    /// Keep a task on the model that started it instead of re-routing every message.
    #[serde(default = "enabled")]
    pub sticky: bool,
    /// When another model takes over mid-task, ask the outgoing one for a
    /// handoff note and send that with recent turns instead of the transcript.
    #[serde(default = "enabled")]
    pub handoff_summary: bool,
    /// How much the prompt's stakes score (constraint phrases, numbered
    /// requirements, several components) adds to Laya's difficulty; 0 turns it off.
    pub stakes_weight: f64,
    /// Also store each prompt's text in the routing-decision log (docs/routing.md).
    /// Off by default: the log keeps only a hash of the prompt.
    #[serde(default)]
    pub log_prompt_text: bool,
    /// How the task x tier table hedges an uncertain tier (docs/routing.md).
    pub tier_hedge: TierHedge,
    /// Hedge when the classifier's confidence in the task kind is below this.
    pub hedge_confidence_below: f64,
    /// Hedge when Laya's difficulty is closer than this to a tier boundary
    /// (`simple_below`, `demanding_above`), in difficulty units (0..1).
    pub hedge_margin_below: f64,
    /// Most rungs one task may climb after failures; 0 turns escalation off.
    pub max_escalations: u32,
    /// The model a plain request goes to (a registry id). The default, `haiku`,
    /// is what the offline comparison in eval/calibration/CLASSIFIER-VS-CASCADE.md
    /// supports: with a realistic escalation signal nothing routed beat it on
    /// pass rate per dollar. `/model`, `--model`, `--mode`, demanding wording and
    /// retries after a failure still choose as before; `classifier.backend =
    /// "laya"` also turns this off, and `""` does too (the scoring heuristic picks).
    pub default_model: String,
    /// Consult the measured task x tier table (`[[table]]` in models.toml).
    /// Off by default: the certified table is opus-only at the data we have.
    pub use_table: bool,
    /// Shadow evaluation: Laya also predicts a route for every request, beside
    /// the one served, and the pair is logged (docs/routing.md). The served
    /// route never changes. Off by default; skipped in serialization while off.
    #[serde(default, skip_serializing_if = "is_false")]
    pub laya_shadow: bool,
}
fn is_false(b: &bool) -> bool {
    !*b
}
/// What to do when the tier is a close call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TierHedge {
    /// Trust the tier.
    Off,
    /// Start one rung higher on the same ladder.
    Rung,
    /// Take the dearer of the picks for the tier and its nearer neighbour.
    Top2,
}
fn enabled() -> bool {
    true
}
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            confidence_margin: 0.035,
            default_mode: Mode::Balanced,
            resume_sessions: true,
            sticky: true,
            handoff_summary: true,
            stakes_weight: 0.30,
            log_prompt_text: false,
            tier_hedge: TierHedge::Rung,
            hedge_confidence_below: 0.6,
            hedge_margin_below: 0.05,
            max_escalations: 2,
            default_model: "haiku".into(),
            use_table: false,
            laya_shadow: false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierBackend {
    /// Jev when TYPESAFE_API_KEY is set, local keywords otherwise.
    Auto,
    /// Local keywords only.
    #[value(name = "keywords")]
    Local,
    /// The downloaded Laya model, on this machine (`nectra classifier laya`).
    Laya,
}
/// Whether processes share one Laya server per user (docs/design/LAYA-SHARED.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayaService {
    /// Use the server, starting it on demand; load in-process if it is absent or refused.
    Auto,
    /// Every process loads the model itself.
    Off,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ClassifierConfig {
    pub backend: ClassifierBackend,
    pub timeout_ms: u64,
    /// Jev difficulty (0..1) below this routes to the simple roles.
    pub simple_below: f64,
    /// Jev difficulty (0..1) above this routes to the demanding role.
    pub demanding_above: f64,
    /// Where `nectra classifier laya` keeps the local model; defaults to the
    /// per-user data directory. Its files are checked against the hashes
    /// pinned in the code.
    pub model_dir: Option<PathBuf>,
    /// Load a model in `model_dir` whose files don't match the pinned hashes,
    /// including the ONNX Runtime library: for your own retrained model.
    pub allow_unpinned_model: bool,
    /// Longest the local model may take per message before Nectra uses
    /// keywords for that message instead. Unset: 5000 on a machine with 2 or
    /// fewer cores or no AVX2, 1000 elsewhere.
    pub laya_timeout_ms: Option<u64>,
    /// Build ONNX Runtime's prepacked weight copies. Off keeps the weights in
    /// the memory-mapped model file: half the private memory, about 15%
    /// slower messages. Unset: off on Linux with under 4 GiB of RAM.
    pub laya_prepacking: Option<bool>,
    /// Unset: `auto` on Linux and macOS with 4 GiB of RAM or more, `off` on
    /// Windows and below 4 GiB. `auto` shares one model between all Nectra processes through a
    /// per-user server (`nectra laya status`); `off` loads it in every process.
    pub laya_service: Option<LayaService>,
    /// The shared server exits, and frees its memory, after this many seconds
    /// without a request.
    pub laya_idle_secs: u64,
}
impl Default for ClassifierConfig {
    fn default() -> Self {
        // ponytail: thresholds eyeballed from a 40-prompt holdout; tune against real chat logs
        Self {
            backend: ClassifierBackend::Auto,
            timeout_ms: 1500,
            simple_below: 0.2,
            demanding_above: 0.6,
            model_dir: None,
            allow_unpinned_model: false,
            laya_timeout_ms: None,
            laya_prepacking: None,
            laya_service: None,
            laya_idle_secs: 600,
        }
    }
}
/// Machine facts every provider gets as system context (`crate::knowledge`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct KnowledgeConfig {
    /// Read only when it and its directory are root's alone (administrators'
    /// on Windows). Unset: nothing is added.
    pub index: Option<PathBuf>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    #[serde(default)]
    pub classifier: ClassifierConfig,
    #[serde(default = "default_gemini")]
    pub gemini: RuntimeConfig,
    #[serde(default = "default_agy")]
    pub agy: RuntimeConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama: Option<crate::ollama::OllamaConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<String>>,
    pub registry: String,
    pub claude: RuntimeConfig,
    pub codex: RuntimeConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
    #[serde(default)]
    pub knowledge: KnowledgeConfig,
}
#[derive(Debug, Clone)]
pub struct Config {
    pub provider_view: crate::executor::native::ProviderView,
    pub skip_permissions: bool,
    /// Launch with no write access whatever the configured permissions, e.g.
    /// to ask the outgoing agent for a handoff note.
    pub read_only: bool,
    /// Answers only: no tool use, file or shell access, enforced by the CLI's
    /// own flags. A runtime that can't be held to that is refused.
    pub no_tools: bool,
    /// Home whose MCP servers are shared between the CLIs at launch; set by the
    /// binary, so library callers and tests never read the user's configs.
    pub mcp_home: Option<PathBuf>,
    /// `nectra run --mcp-config`: exactly these servers, in place of sharing.
    pub mcp_config: Option<crate::mcp::Explicit>,
    /// The loaded `[knowledge] index`, delimited, ready to send.
    pub knowledge: Option<String>,
    pub path: PathBuf,
    pub inner: ConfigFile,
    pub embedded: bool,
}
fn default_gemini() -> RuntimeConfig {
    RuntimeConfig {
        command: "gemini".into(),
        extra_args: vec![],
    }
}

fn default_agy() -> RuntimeConfig {
    RuntimeConfig {
        command: "agy".into(),
        extra_args: vec![],
    }
}

impl Config {
    pub fn ollama_enabled(&self) -> bool {
        self.inner
            .providers
            .as_ref()
            .map_or(self.inner.ollama.is_some(), |p| {
                p.iter().any(|id| id == "ollama")
            })
    }
    pub fn from_defaults() -> Result<Self> {
        let cfg = Self {
            provider_view: Default::default(),
            skip_permissions: false,
            read_only: false,
            no_tools: false,
            mcp_home: None,
            mcp_config: None,
            knowledge: None,
            inner: toml::from_str(DEFAULT_CONFIG)?,
            path: PathBuf::from("<embedded>"),
            embedded: true,
        };
        cfg.validate()?;
        Ok(cfg)
    }
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            return Self::from_path(path);
        }
        if let Some(path) = dirs::config_dir().map(|p| p.join("nectra/config.toml")) {
            match fs::metadata(&path) {
                Ok(_) => return Self::from_path(&path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("checking user config"),
            }
        }
        // Never execute configuration discovered in an arbitrary working directory.
        let cfg = Self {
            provider_view: Default::default(),
            skip_permissions: false,
            read_only: false,
            no_tools: false,
            mcp_home: None,
            mcp_config: None,
            knowledge: None,
            inner: toml::from_str(DEFAULT_CONFIG).context("parsing embedded config")?,
            path: PathBuf::from("<embedded>"),
            embedded: true,
        };
        cfg.validate()?;
        Ok(cfg)
    }
    pub fn from_path(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let cfg = Self {
            provider_view: Default::default(),
            skip_permissions: false,
            read_only: false,
            no_tools: false,
            mcp_home: None,
            mcp_config: None,
            knowledge: None,
            inner: toml::from_str(&text).context("parsing config")?,
            path: path.to_path_buf(),
            embedded: false,
        };
        cfg.validate()?;
        Ok(cfg)
    }
    fn validate(&self) -> Result<()> {
        if let Some(ollama) = &self.inner.ollama {
            ollama.validate()?;
        }
        if let Some(providers) = &self.inner.providers {
            for provider in providers {
                if !crate::setup::PROVIDERS.iter().any(|p| p.id == provider) {
                    bail!("unknown provider in configuration: {provider}");
                }
            }
        }
        let c = &self.inner.classifier;
        if !(0.0..=1.0).contains(&c.simple_below)
            || !(0.0..=1.0).contains(&c.demanding_above)
            || c.simple_below > c.demanding_above
        {
            bail!("classifier thresholds must satisfy 0 <= simple_below <= demanding_above <= 1");
        }
        if self.inner.registry.trim().is_empty() {
            bail!("registry path cannot be empty");
        }
        if !self.inner.routing.confidence_margin.is_finite()
            || !(0.0..=1.0).contains(&self.inner.routing.confidence_margin)
        {
            bail!("confidence_margin must be finite and between 0 and 1");
        }
        let r = &self.inner.routing;
        if !(0.0..=1.0).contains(&r.hedge_confidence_below)
            || !(0.0..=1.0).contains(&r.hedge_margin_below)
        {
            bail!("hedge_confidence_below and hedge_margin_below must be between 0 and 1");
        }
        if !(0.0..=1.0).contains(&self.inner.routing.stakes_weight) {
            bail!("stakes_weight must be between 0 and 1");
        }
        for runtime in [
            &self.inner.claude,
            &self.inner.codex,
            &self.inner.gemini,
            &self.inner.agy,
        ] {
            if runtime.command.trim().is_empty() {
                bail!("runtime command cannot be empty");
            }
            if runtime.command.contains('\0') || runtime.extra_args.iter().any(|a| a.contains('\0'))
            {
                bail!("runtime arguments cannot contain NUL");
            }
            for arg in &runtime.extra_args {
                let flag = arg.split('=').next().unwrap_or(arg);
                if [
                    "--",
                    "--model",
                    "--config",
                    "--profile",
                    "--oss",
                    "--local-provider",
                    "--effort",
                    "--output-format",
                    "--input-format",
                    "--print",
                    "--prompt",
                    "--prompt-interactive",
                    "--experimental-acp",
                    "--fallback-model",
                    "--json",
                    "--json-schema",
                    "--output-schema",
                    "--output-last-message",
                    "--resume",
                    "--continue",
                    "--session-id",
                    "--fork-session",
                ]
                .contains(&flag)
                    || ["-m", "-c", "-p", "-r", "-o"]
                        .iter()
                        .any(|prefix| arg.starts_with(prefix) && !arg.starts_with("--"))
                {
                    bail!("extra_args cannot override routing or prompt transport: {arg}");
                }
            }
        }
        Ok(())
    }
    pub fn registry_path(&self) -> PathBuf {
        let p = PathBuf::from(&self.inner.registry);
        if p.is_absolute() || self.embedded {
            p
        } else {
            self.path.parent().unwrap_or(Path::new(".")).join(p)
        }
    }
    pub fn pretty_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(&self.inner)?)
    }
}
