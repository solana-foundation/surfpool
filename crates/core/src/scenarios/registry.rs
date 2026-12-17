use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::OnceLock,
};

use surfpool_types::{
    KeepAliveAddress, OverrideInstance, OverrideTemplate, PropertyKind, RawEncoding,
    YamlOverrideTemplateCollection,
};

pub const PYTH_V2_IDL_CONTENT: &str = include_str!("./protocols/pyth/v2/idl.json");
pub const PYTH_V2_OVERRIDES_CONTENT: &str = include_str!("./protocols/pyth/v2/overrides.yaml");
pub const PYTH_V2_KEEP_ALIVE_CONTENT: &str = include_str!("./protocols/pyth/v2/keep-alive.yaml");
pub const PYTH_CORE_COMPATIBLE_V2_IDL_CONTENT: &str =
    include_str!("./protocols/pyth/core-compatible/v2/idl.json");
pub const PYTH_CORE_COMPATIBLE_V2_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/pyth/core-compatible/v2/overrides.yaml");
pub const PYTH_CORE_COMPATIBLE_V2_KEEP_ALIVE_CONTENT: &str =
    include_str!("./protocols/pyth/core-compatible/v2/keep-alive.yaml");

pub const CHAINLINK_V1_IDL_CONTENT: &str = include_str!("./protocols/chainlink/v1/idl.json");
pub const CHAINLINK_V1_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/chainlink/v1/overrides.yaml");

pub const JUPITER_V6_IDL_CONTENT: &str = include_str!("./protocols/jupiter/v6/idl.json");
pub const JUPITER_V6_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/jupiter/v6/overrides.yaml");

pub const RAYDIUM_CLMM_IDL_CONTENT: &str = include_str!("./protocols/raydium/clmm/v1/idl.json");
pub const RAYDIUM_CLMM_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/raydium/clmm/v1/overrides.yaml");

pub const RAYDIUM_AMM_V4_IDL_CONTENT: &str = include_str!("./protocols/raydium/v4/idl.json");
pub const RAYDIUM_AMM_V4_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/raydium/v4/overrides.yaml");

pub const RAYDIUM_CPMM_IDL_CONTENT: &str = include_str!("./protocols/raydium/cpmm/v1/idl.json");
pub const RAYDIUM_CPMM_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/raydium/cpmm/v1/overrides.yaml");

pub const METEORA_DLMM_IDL_CONTENT: &str = include_str!("./protocols/meteora/dlmm/v1/idl.json");
pub const METEORA_DLMM_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/meteora/dlmm/v1/overrides.yaml");

pub const METEORA_DAMM_V2_IDL_CONTENT: &str =
    include_str!("./protocols/meteora/damm-v2/v1/idl.json");
pub const METEORA_DAMM_V2_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/meteora/damm-v2/v1/overrides.yaml");
pub const KAMINO_V1_IDL_CONTENT: &str = include_str!("./protocols/kamino/v1/idl.json");
pub const KAMINO_V1_OVERRIDES_CONTENT: &str = include_str!("./protocols/kamino/v1/overrides.yaml");

pub const SOLFI_ORACLE_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/solfi/v2/oracle-overrides.yaml");
pub const SOLFI_MARKET_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/solfi/v2/market-overrides.yaml");
pub const SOLFI_VAULT_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/solfi/v2/vault-overrides.yaml");
pub const SOLFI_KEEP_ALIVE_CONTENT: &str = include_str!("./protocols/solfi/v2/keep-alive.yaml");

pub const BISONFI_OVERRIDES_CONTENT: &str = include_str!("./protocols/bisonfi/overrides.yaml");
pub const BISONFI_KEEP_ALIVE_CONTENT: &str = include_str!("./protocols/bisonfi/keep-alive.yaml");

pub const KAMINO_SCOPE_IDL_CONTENT: &str = include_str!("./protocols/kamino/scope/v1/idl.json");
pub const KAMINO_SCOPE_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/kamino/scope/v1/overrides.yaml");

pub const KAMINO_FARMS_IDL_CONTENT: &str = include_str!("./protocols/kamino/farms/v1/idl.json");
pub const KAMINO_FARMS_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/kamino/farms/v1/overrides.yaml");

pub const KAMINO_SWAP_IDL_CONTENT: &str = include_str!("./protocols/kamino/swap/v1/idl.json");
pub const KAMINO_SWAP_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/kamino/swap/v1/overrides.yaml");

pub const KAMINO_VAULT_IDL_CONTENT: &str = include_str!("./protocols/kamino/vault/v1/idl.json");
pub const KAMINO_VAULT_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/kamino/vault/v1/overrides.yaml");

pub const KAMINO_LIQUIDITY_IDL_CONTENT: &str =
    include_str!("./protocols/kamino/liquidity/v1/idl.json");
pub const KAMINO_LIQUIDITY_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/kamino/liquidity/v1/overrides.yaml");

pub const GOONFI_ORACLE_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/goonfi/v2/oracle-overrides.yaml");
pub const GOONFI_MARKET_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/goonfi/v2/market-overrides.yaml");
pub const GOONFI_VAULT_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/goonfi/v2/vault-overrides.yaml");
pub const GOONFI_KEEP_ALIVE_CONTENT: &str = include_str!("./protocols/goonfi/v2/keep-alive.yaml");

pub const HUMIDIFI_MARKET_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/humidifi/v8/market-overrides.yaml");
pub const HUMIDIFI_VAULT_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/humidifi/v8/vault-overrides.yaml");
pub const HUMIDIFI_KEEP_ALIVE_CONTENT: &str =
    include_str!("./protocols/humidifi/v8/keep-alive.yaml");

pub const WHIRLPOOL_IDL_CONTENT: &str = include_str!("./protocols/whirlpool/v1/idl.json");
pub const WHIRLPOOL_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/whirlpool/v1/overrides.yaml");

pub const SPL_TOKEN_OVERRIDES_CONTENT: &str = include_str!("./protocols/spl-token/overrides.yaml");

pub const PUMP_V1_IDL_CONTENT: &str = include_str!("./protocols/pump/v1/idl.json");
pub const PUMP_V1_OVERRIDES_CONTENT: &str = include_str!("./protocols/pump/v1/overrides.yaml");

pub const PUMP_AMM_V1_IDL_CONTENT: &str = include_str!("./protocols/pump-amm/v1/idl.json");
pub const PUMP_AMM_V1_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/pump-amm/v1/overrides.yaml");

pub const PHOENIX_ETERNAL_IDL_CONTENT: &str =
    include_str!("./protocols/phoenix-eternal/v1/idl.json");
pub const PHOENIX_ETERNAL_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/phoenix-eternal/v1/overrides.yaml");

pub const OPENBOOK_V2_IDL_CONTENT: &str = include_str!("./protocols/openbook/v2/idl.json");
pub const OPENBOOK_V2_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/openbook/v2/overrides.yaml");
pub const PANCAKESWAP_V1_IDL_CONTENT: &str = include_str!("./protocols/pancakeswap/v1/idl.json");
pub const PANCAKESWAP_V1_OVERRIDES_CONTENT: &str =
    include_str!("./protocols/pancakeswap/v1/overrides.yaml");

/// Registry for managing override templates loaded from YAML files
#[derive(Clone, Debug, Default)]
pub struct TemplateRegistry {
    /// Map of template ID to template
    pub templates: BTreeMap<String, OverrideTemplate>,
    /// Keep-alive templates, which override templates import. [`TemplateRegistry::get`] finds them
    /// so overrides can apply them, but they are never listed: users do not pick them.
    pub keep_alive_templates: BTreeMap<String, OverrideTemplate>,
}

/// The bundled template registry, parsed once and reused by scenario execution.
pub fn template_registry() -> &'static TemplateRegistry {
    static REGISTRY: OnceLock<TemplateRegistry> = OnceLock::new();
    REGISTRY.get_or_init(TemplateRegistry::new)
}

/// Returns only values that represent writable account fields, excluding address and catalog
/// selectors used to resolve the target account.
pub(crate) fn account_data_values(
    instance: &OverrideInstance,
    template: Option<&OverrideTemplate>,
) -> (HashMap<String, serde_json::Value>, usize, usize) {
    let mut pda_refs = instance.account.get_pda_seed_references();
    pda_refs.extend(
        template
            .into_iter()
            .flat_map(OverrideTemplate::keep_alive_pda_seeds),
    );
    // Keep-alive inputs only name the account a keep-alive writes, so they count as selectors.
    let constant_refs: HashSet<&str> = template
        .into_iter()
        .flat_map(|template| {
            template
                .properties
                .iter()
                .filter(|property| property.is_constant_ref())
                .map(|property| property.path.as_str())
                .chain(template.keep_alive_inputs())
        })
        .collect();
    let values = instance
        .values
        .iter()
        .filter(|(key, _)| !pda_refs.contains(key) && !constant_refs.contains(key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (values, pda_refs.len(), constant_refs.len())
}

impl TemplateRegistry {
    /// Create a new template registry
    pub fn new() -> Self {
        let mut default = Self::default();
        default.load_pyth_overrides();
        default.load_chainlink_overrides();
        default.load_jupiter_overrides();
        default.load_raydium_overrides();
        default.load_meteora_overrides();
        default.load_kamino_overrides();
        default.load_goonfi_overrides();
        default.load_humidifi_overrides();
        default.load_solfi_overrides();
        default.load_bisonfi_overrides();
        default.load_whirlpool_overrides();
        default.load_spl_token_overrides();
        default.load_pump_overrides();
        default.load_phoenix_overrides();
        default.load_openbook_overrides();
        default.load_pancakeswap_overrides();
        if let Err(e) = default.check_keep_alive_imports() {
            panic!("unable to load the override templates: {e}");
        }
        default
    }

    /// Loads a protocol's keep-alive file: plain override templates that other templates import
    /// and users never list or pick. IDs must be unused.
    pub fn load_keep_alive(
        &mut self,
        idl: Option<anchor_lang_idl::types::Idl>,
        content: &str,
        protocol_name: &str,
    ) {
        let what = format!("{protocol_name} keep-alive");
        let collection = serde_yaml::from_str::<YamlOverrideTemplateCollection>(content)
            .unwrap_or_else(|e| panic!("unable to load {what}: {e}"));
        let templates = Self::build_templates(idl, collection, &what);
        for template in &templates {
            if self.templates.contains_key(&template.id)
                || self.keep_alive_templates.contains_key(&template.id)
            {
                panic!("unable to load {what}: '{}' is already an ID", template.id);
            }
            if !template.keep_alive.is_empty() {
                panic!(
                    "unable to load {what}: '{}' is a keep-alive template and cannot import keep-alive",
                    template.id
                );
            }
        }
        for template in templates {
            self.keep_alive_templates
                .insert(template.id.clone(), template);
        }
    }

    /// A keep-alive template by ID.
    pub fn keep_alive_template(&self, id: &str) -> Option<&OverrideTemplate> {
        self.keep_alive_templates.get(id)
    }

    /// Fails on a keep-alive import the registry cannot apply: its template must be a loaded
    /// keep-alive template that has every property it sets, and an input address must name a
    /// pubkey input of the importing template.
    pub fn check_keep_alive_imports(&self) -> Result<(), String> {
        for template in self.templates.values() {
            for import in &template.keep_alive {
                let fail = |reason: String| {
                    Err(format!(
                        "template '{}' failed to import keep-alive '{}': {reason}",
                        template.id, import.template
                    ))
                };
                import.validate().or_else(fail)?;
                let Some(keep_alive) = self.keep_alive_templates.get(&import.template) else {
                    return fail("no keep-alive file defines it".to_string());
                };
                for (path, value) in &import.values {
                    let Some(property) = keep_alive.properties.iter().find(|p| &p.path == path)
                    else {
                        return fail(format!("it has no property '{path}'"));
                    };
                    // A slot encoding writes the current slot plus the value, so `$slot` would
                    // write twice the slot.
                    let is_placeholder = value.as_str().is_some_and(|v| v.trim().starts_with('$'));
                    if is_placeholder
                        && matches!(
                            property.encoding,
                            Some(RawEncoding::Slot { .. } | RawEncoding::SlotXor { .. })
                        )
                    {
                        return fail(format!(
                            "'{path}' is slot-encoded and already tracks the slot: give it a lead, \
                             not {value}"
                        ));
                    }
                }
                if let KeepAliveAddress::Input(name) = &import.address {
                    let is_pubkey_input = template.properties.iter().any(|property| {
                        &property.path == name
                            && matches!(
                                &property.kind,
                                PropertyKind::Input { value_type }
                                    if *value_type == anchor_lang_idl::types::IdlType::Pubkey
                            )
                    });
                    if !is_pubkey_input {
                        return fail(format!("'{name}' is not a pubkey input of the template"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn load_pyth_overrides(&mut self) {
        self.load_protocol_overrides(PYTH_V2_IDL_CONTENT, PYTH_V2_OVERRIDES_CONTENT, "pyth");
        let idl = serde_json::from_str(PYTH_V2_IDL_CONTENT).expect("pyth idl");
        self.load_keep_alive(Some(idl), PYTH_V2_KEEP_ALIVE_CONTENT, "pyth");
        self.load_protocol_overrides(
            PYTH_CORE_COMPATIBLE_V2_IDL_CONTENT,
            PYTH_CORE_COMPATIBLE_V2_OVERRIDES_CONTENT,
            "pyth-core-compatible",
        );
        let idl = serde_json::from_str(PYTH_CORE_COMPATIBLE_V2_IDL_CONTENT)
            .expect("pyth core compatible idl");
        self.load_keep_alive(
            Some(idl),
            PYTH_CORE_COMPATIBLE_V2_KEEP_ALIVE_CONTENT,
            "pyth-core-compatible",
        );
    }

    pub fn load_chainlink_overrides(&mut self) {
        self.load_raw_layout_overrides(CHAINLINK_V1_OVERRIDES_CONTENT, "chainlink");
    }

    pub fn load_jupiter_overrides(&mut self) {
        self.load_protocol_overrides(
            JUPITER_V6_IDL_CONTENT,
            JUPITER_V6_OVERRIDES_CONTENT,
            "jupiter",
        );
    }

    pub fn load_meteora_overrides(&mut self) {
        self.load_protocol_overrides(
            METEORA_DLMM_IDL_CONTENT,
            METEORA_DLMM_OVERRIDES_CONTENT,
            "meteora",
        );
        self.load_protocol_overrides(
            METEORA_DAMM_V2_IDL_CONTENT,
            METEORA_DAMM_V2_OVERRIDES_CONTENT,
            "meteora",
        );
    }

    pub fn load_raydium_overrides(&mut self) {
        self.load_protocol_overrides(
            RAYDIUM_CLMM_IDL_CONTENT,
            RAYDIUM_CLMM_OVERRIDES_CONTENT,
            "raydium",
        );
        self.load_protocol_overrides(
            RAYDIUM_AMM_V4_IDL_CONTENT,
            RAYDIUM_AMM_V4_OVERRIDES_CONTENT,
            "raydium",
        );
        self.load_protocol_overrides(
            RAYDIUM_CPMM_IDL_CONTENT,
            RAYDIUM_CPMM_OVERRIDES_CONTENT,
            "raydium",
        );
    }

    pub fn load_solfi_overrides(&mut self) {
        self.load_raw_layout_overrides(SOLFI_ORACLE_OVERRIDES_CONTENT, "solfi-oracle");
        self.load_raw_layout_overrides(SOLFI_MARKET_OVERRIDES_CONTENT, "solfi-market");
        self.load_raw_layout_overrides(SOLFI_VAULT_OVERRIDES_CONTENT, "solfi-vault");
        self.load_keep_alive(None, SOLFI_KEEP_ALIVE_CONTENT, "solfi");
    }

    pub fn load_bisonfi_overrides(&mut self) {
        self.load_raw_layout_overrides(BISONFI_OVERRIDES_CONTENT, "bisonfi");
        self.load_keep_alive(None, BISONFI_KEEP_ALIVE_CONTENT, "bisonfi");
    }

    pub fn load_kamino_overrides(&mut self) {
        self.load_protocol_overrides(KAMINO_V1_IDL_CONTENT, KAMINO_V1_OVERRIDES_CONTENT, "kamino");

        self.load_protocol_overrides(
            KAMINO_SCOPE_IDL_CONTENT,
            KAMINO_SCOPE_OVERRIDES_CONTENT,
            "kamino-scope",
        );

        self.load_protocol_overrides(
            KAMINO_FARMS_IDL_CONTENT,
            KAMINO_FARMS_OVERRIDES_CONTENT,
            "kamino-farms",
        );

        self.load_protocol_overrides(
            KAMINO_SWAP_IDL_CONTENT,
            KAMINO_SWAP_OVERRIDES_CONTENT,
            "kamino-swap",
        );

        self.load_protocol_overrides(
            KAMINO_VAULT_IDL_CONTENT,
            KAMINO_VAULT_OVERRIDES_CONTENT,
            "kamino-vault",
        );

        self.load_protocol_overrides(
            KAMINO_LIQUIDITY_IDL_CONTENT,
            KAMINO_LIQUIDITY_OVERRIDES_CONTENT,
            "kamino-liquidity",
        );
    }

    pub fn load_goonfi_overrides(&mut self) {
        self.load_raw_layout_overrides(GOONFI_ORACLE_OVERRIDES_CONTENT, "goonfi-oracle");
        self.load_raw_layout_overrides(GOONFI_MARKET_OVERRIDES_CONTENT, "goonfi-market");
        self.load_raw_layout_overrides(GOONFI_VAULT_OVERRIDES_CONTENT, "goonfi-vault");
        self.load_keep_alive(None, GOONFI_KEEP_ALIVE_CONTENT, "goonfi");
    }

    pub fn load_humidifi_overrides(&mut self) {
        self.load_raw_layout_overrides(HUMIDIFI_MARKET_OVERRIDES_CONTENT, "humidifi-market");
        self.load_raw_layout_overrides(HUMIDIFI_VAULT_OVERRIDES_CONTENT, "humidifi-vault");
        self.load_keep_alive(None, HUMIDIFI_KEEP_ALIVE_CONTENT, "humidifi");
    }

    pub fn load_whirlpool_overrides(&mut self) {
        self.load_protocol_overrides(
            WHIRLPOOL_IDL_CONTENT,
            WHIRLPOOL_OVERRIDES_CONTENT,
            "whirlpool",
        );
    }

    pub fn load_spl_token_overrides(&mut self) {
        self.load_raw_layout_overrides(SPL_TOKEN_OVERRIDES_CONTENT, "spl-token");
    }

    pub fn load_pump_overrides(&mut self) {
        self.load_protocol_overrides(PUMP_V1_IDL_CONTENT, PUMP_V1_OVERRIDES_CONTENT, "pump");
        self.load_protocol_overrides(
            PUMP_AMM_V1_IDL_CONTENT,
            PUMP_AMM_V1_OVERRIDES_CONTENT,
            "pump-amm",
        );
    }

    pub fn load_phoenix_overrides(&mut self) {
        self.load_protocol_overrides(
            PHOENIX_ETERNAL_IDL_CONTENT,
            PHOENIX_ETERNAL_OVERRIDES_CONTENT,
            "phoenix-eternal",
        );
    }

    pub fn load_openbook_overrides(&mut self) {
        self.load_protocol_overrides(
            OPENBOOK_V2_IDL_CONTENT,
            OPENBOOK_V2_OVERRIDES_CONTENT,
            "openbook",
        );
    }

    pub fn load_pancakeswap_overrides(&mut self) {
        self.load_protocol_overrides(
            PANCAKESWAP_V1_IDL_CONTENT,
            PANCAKESWAP_V1_OVERRIDES_CONTENT,
            "pancakeswap",
        );
    }

    fn load_protocol_overrides(
        &mut self,
        idl_content: &str,
        overrides_content: &str,
        protocol_name: &str,
    ) {
        let idl = match serde_json::from_str(idl_content) {
            Ok(idl) => idl,
            Err(e) => panic!("unable to load {} idl: {}", protocol_name, e),
        };
        self.load_collection(Some(idl), overrides_content, protocol_name);
    }

    /// For programs that publish no IDL. Their templates must carry a `raw_layout` and spell out
    /// every property description, since there is no schema to fall back on.
    pub fn load_raw_layout_overrides(&mut self, overrides_content: &str, protocol_name: &str) {
        self.load_collection(None, overrides_content, protocol_name);
    }

    fn load_collection(
        &mut self,
        idl: Option<anchor_lang_idl::types::Idl>,
        overrides_content: &str,
        protocol_name: &str,
    ) {
        let collection =
            match serde_yaml::from_str::<YamlOverrideTemplateCollection>(overrides_content) {
                Ok(c) => c,
                Err(e) => panic!("unable to load {} overrides: {}", protocol_name, e),
            };
        let templates =
            Self::build_templates(idl, collection, &format!("{protocol_name} overrides"));

        // Register each template
        for template in templates {
            let template_id = template.id.clone();
            self.templates.insert(template_id.clone(), template);
        }
    }

    /// Converts and validates a whole collection before anything is registered, so one malformed
    /// entry cannot leave its valid siblings partially registered.
    fn build_templates(
        idl: Option<anchor_lang_idl::types::Idl>,
        collection: YamlOverrideTemplateCollection,
        what: &str,
    ) -> Vec<OverrideTemplate> {
        match (idl.is_some(), collection.raw_layout) {
            (true, true) => panic!(
                "unable to load {what}: a collection cannot contain both an IDL and raw_layout"
            ),
            (false, false) => {
                panic!("unable to load {what}: an IDL-less collection must set raw_layout: true")
            }
            _ => {}
        }
        let requires_raw_layout = idl.is_none();

        // Convert all templates in the collection
        let templates = collection
            .to_override_templates(idl)
            .unwrap_or_else(|e| panic!("unable to load {what}: {e}"));

        if requires_raw_layout {
            for template in &templates {
                template.validate_raw_layout().unwrap_or_else(|e| {
                    panic!(
                        "unable to load {what}: invalid raw-layout template '{}': {e}",
                        template.id
                    )
                });
                for property in &template.properties {
                    if property
                        .description
                        .as_deref()
                        .is_none_or(|description| description.trim().is_empty())
                    {
                        panic!(
                            "unable to load {what}: raw-layout property '{}:{}' must define a description",
                            template.id, property.path
                        );
                    }
                }
            }
        }
        templates
    }

    /// Get a template by ID
    pub fn get(&self, template_id: &str) -> Option<&OverrideTemplate> {
        self.templates
            .get(template_id)
            .or_else(|| self.keep_alive_templates.get(template_id))
    }

    /// Get all templates
    pub fn all(&self) -> Vec<&OverrideTemplate> {
        self.templates.values().collect()
    }

    /// Get templates for a specific protocol
    pub fn by_protocol(&self, protocol: &str) -> Vec<&OverrideTemplate> {
        self.templates
            .values()
            .filter(|t| t.protocol.eq_ignore_ascii_case(protocol))
            .collect()
    }

    /// Get templates matching any of the given tags
    pub fn by_tags(&self, tags: &[String]) -> Vec<&OverrideTemplate> {
        self.templates
            .values()
            .filter(|t| t.tags.iter().any(|tag| tags.contains(tag)))
            .collect()
    }

    /// Get the number of loaded templates
    pub fn count(&self) -> usize {
        self.templates.len()
    }

    /// Check if a template exists
    pub fn contains(&self, template_id: &str) -> bool {
        self.templates.contains_key(template_id)
    }

    /// List all template IDs
    pub fn list_ids(&self) -> Vec<String> {
        self.templates.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeSet, HashMap},
        str::FromStr,
    };

    use solana_pubkey::Pubkey;
    use surfpool_types::{AccountAddress, PdaSeed};

    use super::*;
    use crate::surfnet::svm::SurfnetSvm;

    #[test]
    fn collection_llm_context_leads_every_template_context() {
        let collection: YamlOverrideTemplateCollection = serde_yaml::from_str(
            r#"
protocol: Example
version: v1
raw_layout: true
llm_context: |
  Shared lookup.
templates:
  - id: with-own
    name: With own
    description: Has its own context
    address:
      type: pubkey
    llm_context: |
      Own guidance.
  - id: without-own
    name: Without own
    description: Has no context of its own
    address:
      type: pubkey
"#,
        )
        .unwrap();
        let templates = collection.to_override_templates(None).unwrap();
        assert_eq!(
            templates[0].llm_context.as_deref(),
            Some("Shared lookup.\n\nOwn guidance.\n")
        );
        assert_eq!(
            templates[1].llm_context.as_deref(),
            Some("Shared lookup.\n")
        );
    }

    #[test]
    fn account_data_values_exclude_constant_ref_selectors() {
        let registry = TemplateRegistry::new();
        let template = registry
            .get("pyth-price-feed-v2")
            .expect("template with a constant_ref");
        let instance = OverrideInstance::new(
            template.id.clone(),
            0,
            AccountAddress::Pubkey(Pubkey::default().to_string()),
        )
        .with_values(HashMap::from([
            ("feed_id".to_string(), serde_json::json!("selected-feed")),
            ("posted_slot".to_string(), serde_json::json!(1)),
        ]));

        let (values, pda_refs, constant_refs) = account_data_values(&instance, Some(template));
        assert_eq!(pda_refs, 0);
        assert_eq!(constant_refs, 1);
        assert_eq!(
            values,
            HashMap::from([("posted_slot".to_string(), serde_json::json!(1))])
        );
    }

    #[test]
    fn raydium_config_index_options_derive_their_documented_address() {
        let registry = TemplateRegistry::new();
        let template = registry.get("raydium-clmm-custom").expect("template");

        let AccountAddress::Pda { seeds, .. } = &template.address else {
            panic!("the pool address is a PDA");
        };
        let derived_pda_seed = seeds
            .iter()
            .find(|seed| matches!(seed, PdaSeed::DerivedPda { .. }))
            .expect("the pool PDA derives the amm config PDA");

        let options = &template
            .constants
            .get("amm_config_index")
            .expect("amm_config_index constant")
            .options;
        assert!(!options.is_empty(), "the fee tiers are the fixture here");

        for option in options {
            let expected = option
                .metadata
                .get("derived_address")
                .and_then(|address| address.as_str())
                .map(|address| Pubkey::from_str(address).expect("a valid address"))
                .unwrap_or_else(|| panic!("option {} documents no derived_address", option.id));

            let values = HashMap::from([(
                "config_index".to_string(),
                serde_json::Value::String(option.value.clone()),
            )]);
            let bytes = derived_pda_seed
                .to_bytes(Some(&values))
                .unwrap_or_else(|| panic!("option {} did not resolve", option.id));

            assert_eq!(
                Pubkey::try_from(bytes.as_slice()).expect("32 bytes"),
                expected,
                "option {}",
                option.id
            );
        }
    }

    /// The expected address is not ours: SOL/USDC at fee tier 1 holds a live CLMM
    /// PoolState on mainnet (owner CAMMCzo5…, discriminator 247 237 227 245 215 195 222 70),
    /// so this pins the whole chain — catalogue value, config PDA, pool PDA — against
    /// something outside the fixtures. Mint order is part of the recipe: Raydium expects
    /// the lower mint first, and the reversed order derives an address that holds nothing.
    #[test]
    fn raydium_template_derives_the_live_sol_usdc_pool() {
        let registry = TemplateRegistry::new();
        let template = registry.get("raydium-clmm-custom").expect("template");
        let sol = "So11111111111111111111111111111111111111112";
        let usdc = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

        let values = |mint_0: &str, mint_1: &str| {
            HashMap::from([
                (
                    "config_index".to_string(),
                    serde_json::Value::String("1".to_string()),
                ),
                (
                    "token_mint_0".to_string(),
                    serde_json::Value::String(mint_0.to_string()),
                ),
                (
                    "token_mint_1".to_string(),
                    serde_json::Value::String(mint_1.to_string()),
                ),
            ])
        };

        assert_eq!(
            template
                .address
                .resolve(Some(&values(sol, usdc)))
                .expect("resolves"),
            Pubkey::from_str("3tD34VtprDSkYCnATtQLCiVgTkECU3d12KtjupeR6N2X").expect("address"),
        );

        assert_ne!(
            template
                .address
                .resolve(Some(&values(usdc, sol)))
                .expect("resolves"),
            Pubkey::from_str("3tD34VtprDSkYCnATtQLCiVgTkECU3d12KtjupeR6N2X").expect("address"),
            "swapping the mints must not land on the same pool"
        );
    }

    #[test]
    fn raydium_pool_address_needs_every_seed_to_resolve() {
        let registry = TemplateRegistry::new();
        let template = registry.get("raydium-clmm-custom").expect("template");

        let mints: Vec<String> = template
            .constants
            .get("token_mint")
            .expect("token_mint constant")
            .options
            .iter()
            .take(2)
            .map(|option| option.value.clone())
            .collect();
        assert_eq!(mints.len(), 2, "the pool address needs two mints");

        let mut values = HashMap::from([
            (
                "config_index".to_string(),
                serde_json::Value::String("1".to_string()),
            ),
            (
                "token_mint_0".to_string(),
                serde_json::Value::String(mints[0].clone()),
            ),
            (
                "token_mint_1".to_string(),
                serde_json::Value::String(mints[1].clone()),
            ),
        ]);

        assert!(
            template.address.resolve(Some(&values)).is_some(),
            "every seed resolves, so the pool address does too"
        );

        values.remove("config_index");
        assert_eq!(
            template.address.resolve(Some(&values)),
            None,
            "a seed that cannot resolve must not derive a shorter address"
        );
    }

    /// Both singleton addresses are documented in pump-public-docs: the Pump Global
    /// account at 4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf and the PumpSwap
    /// GlobalConfig at ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw.
    #[test]
    fn pump_singletons_derive_their_documented_addresses() {
        let registry = TemplateRegistry::new();

        let global = registry.get("pump-global").expect("template");
        assert_eq!(
            global.address.resolve(None).expect("resolves"),
            Pubkey::from_str("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf").expect("address"),
        );

        let config = registry.get("pump-amm-global-config").expect("template");
        assert_eq!(
            config.address.resolve(None).expect("resolves"),
            Pubkey::from_str("ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw").expect("address"),
        );
    }

    /// The expected addresses are not ours. pump-public-docs (PUMP_SWAP_README.md)
    /// documents the canonical pool GseMAnNDvntR5uFePZ51yZBXzNSn7GdFPkfHwfr6d77J of the
    /// migrated coin 7LSsEoJG…pump, with the Pump pool-authority PDA 9XDYTfQK… as its
    /// creator, so deriving both pins the whole canonical chain: index 0 as u16 LE, the
    /// nested pool-authority PDA, the base mint, and wrapped SOL. The bonding curve
    /// address was checked against mainnet on 2026-08-06: owner 6EF8rrec…, discriminator
    /// 23 183 248 55 96 216 172 96 (BondingCurve), complete = true.
    #[test]
    fn pump_templates_derive_the_documented_migrated_coin_accounts() {
        let registry = TemplateRegistry::new();
        let mint = "7LSsEoJGhLeZzGvDofTdNg7M3JttxQqGWNLo6vWMpump";

        let curve = registry.get("pump-bonding-curve-custom").expect("template");
        let values = HashMap::from([(
            "token_mint".to_string(),
            serde_json::Value::String(mint.to_string()),
        )]);
        assert_eq!(
            curve.address.resolve(Some(&values)).expect("resolves"),
            Pubkey::from_str("3MUkKMbuornHohtAtzrToSzqkj1gEEhQqYVz8sZnmQg1").expect("address"),
        );

        let pool = registry.get("pump-amm-canonical-pool").expect("template");
        let values = HashMap::from([(
            "base_mint".to_string(),
            serde_json::Value::String(mint.to_string()),
        )]);

        let AccountAddress::Pda { seeds, .. } = &pool.address else {
            panic!("the pool address is a PDA");
        };
        let pool_authority = seeds
            .iter()
            .find(|seed| matches!(seed, PdaSeed::DerivedPda { .. }))
            .expect("the pool PDA derives the pool authority PDA")
            .to_bytes(Some(&values))
            .expect("the pool authority resolves");
        assert_eq!(
            Pubkey::try_from(pool_authority.as_slice()).expect("32 bytes"),
            Pubkey::from_str("9XDYTfQKwW8sHPqnFdUreMmtmffmkHVPGTNV2e3LKxNW").expect("address"),
        );

        assert_eq!(
            pool.address.resolve(Some(&values)).expect("resolves"),
            Pubkey::from_str("GseMAnNDvntR5uFePZ51yZBXzNSn7GdFPkfHwfr6d77J").expect("address"),
        );
    }

    #[test]
    fn pump_pool_virtual_quote_reserves_takes_the_pool_by_address() {
        let registry = TemplateRegistry::new();
        let template = registry.get("pump-amm-pool-state").expect("template");
        assert!(!template.raw_layout);
        assert_eq!(template.address, AccountAddress::Pubkey(String::new()));

        let property = template
            .properties
            .iter()
            .find(|p| p.path == "virtual_quote_reserves")
            .expect("pump-amm-pool-state writes virtual_quote_reserves");
        assert_eq!(property.offset, None);
        assert_eq!(property.encoding, None);
        assert_eq!(
            Some(property),
            registry
                .get("pump-amm-canonical-pool")
                .expect("template")
                .properties
                .iter()
                .find(|p| p.path == "virtual_quote_reserves")
        );
    }

    #[test]
    fn pump_pool_address_needs_every_seed_to_resolve() {
        let registry = TemplateRegistry::new();
        let template = registry.get("pump-amm-canonical-pool").expect("template");

        assert_eq!(
            template.address.resolve(Some(&HashMap::new())),
            None,
            "a missing base mint must not derive a shorter address"
        );
    }

    /// The bundled `Pool` type is 287 bytes with `virtual_quote_reserves` as an i128 at bytes
    /// 245..261. An IDL write decodes the whole type, so it fails on a shorter pool.
    #[test]
    fn pump_virtual_quote_reserves_writes_only_bytes_245_to_261() {
        const POOL_IDL_LEN: usize = 287;
        let registry = TemplateRegistry::new();
        let template = registry.get("pump-amm-canonical-pool").expect("template");
        let idl = template.idl.as_ref().expect("IDL");
        let values = HashMap::from([
            (
                "virtual_quote_reserves".to_string(),
                serde_json::json!("-170141183460469231731687303715884105728"),
            ),
            (
                "base_mint".to_string(),
                serde_json::json!("7LSsEoJGhLeZzGvDofTdNg7M3JttxQqGWNLo6vWMpump"),
            ),
        ]);
        let (account_values, ..) = account_data_values(
            &OverrideInstance::new(template.id.clone(), 0, template.address.clone())
                .with_values(values),
            Some(template),
        );
        assert_eq!(
            account_values.keys().collect::<Vec<_>>(),
            ["virtual_quote_reserves"]
        );

        let mut pool: Vec<u8> = (0..300).map(|i| i as u8).collect();
        for bool_offset in [243, 244, 269, 270] {
            pool[bool_offset] = 1;
        }
        let forged = [
            &pool[..8],
            &SurfnetSvm::get_forged_idl_type_data(&pool[8..], idl, "Pool", &account_values)
                .unwrap(),
        ]
        .concat();
        assert_eq!(forged.len(), pool.len());
        assert_eq!(forged[..245], pool[..245]);
        assert_eq!(forged[245..261], i128::MIN.to_le_bytes());
        assert_eq!(forged[261..], pool[261..]);

        for len in [211, 243, 244, 245, 260, 261, 270, 271, POOL_IDL_LEN - 1] {
            let error =
                SurfnetSvm::get_forged_idl_type_data(&pool[8..len], idl, "Pool", &account_values)
                    .unwrap_err();
            assert!(
                error.to_string().contains("Failed to deserialize"),
                "{len}: {error}"
            );
        }
        SurfnetSvm::get_forged_idl_type_data(&pool[8..POOL_IDL_LEN], idl, "Pool", &account_values)
            .expect("a pool as long as its IDL type");
    }

    #[test]
    fn test_registry_loads_all_protocols() {
        let registry = TemplateRegistry::new();

        // Pyth (2) + Chainlink (1) + Jupiter (1) + Raydium CLMM (3) + Raydium AMM v4 (3)
        // + Raydium CPMM (2) + Meteora (DLMM 1, DAMM v2 2)
        // + Kamino (Lend 17, Scope 3, Farms 5, Swap 2, Vault 5, Liquidity 4 = 36)
        // + Whirlpool (2) + SPL Token (2) + Pump (2) + PumpSwap (3) + GoonFi (4) + HumidiFi (3)
        // + SolFi (4) + BisonFi (3) + Phoenix Eternal (22) + OpenBook v2 (2)
        // + PancakeSwap CLMM (2) = 100
        assert_eq!(
            registry.count(),
            100,
            "Registry should load 100 templates total"
        );

        assert!(registry.contains("pyth-price-feed-v2"));
        assert!(registry.contains("pyth-core-compatible-price-feed-v2"));

        assert!(registry.contains("chainlink-data-feed"));

        assert!(registry.contains("jupiter-token-ledger-override"));

        assert!(registry.contains("raydium-clmm-custom"));
        assert!(registry.contains("raydium-clmm-pool-state"));
        assert!(registry.contains("raydium-clmm-amm-config"));

        assert!(registry.contains("raydium-amm-pool-state"));
        assert!(registry.contains("raydium-amm-fees"));
        assert!(registry.contains("raydium-amm-swap-stats"));

        assert!(registry.contains("raydium-cpmm-pool-state"));
        assert!(registry.contains("raydium-cpmm-amm-config"));

        assert!(registry.contains("meteora-dlmm-pool-state"));
        assert!(registry.contains("meteora-damm-v2-pool-state"));
        assert!(registry.contains("meteora-damm-v2-pool-fees"));

        assert!(registry.contains("kamino-reserve-state"));
        assert!(registry.contains("kamino-reserve-config"));
        assert!(registry.contains("kamino-reserve-status"));
        assert!(registry.contains("kamino-reserve-limits"));
        assert!(registry.contains("kamino-reserve-fees"));
        assert!(registry.contains("kamino-reserve-interest-rate"));
        assert!(registry.contains("kamino-reserve-oracle"));
        assert!(registry.contains("kamino-obligation-health"));
        assert!(registry.contains("kamino-obligation-positions"));
        assert!(registry.contains("kamino-obligation-orders"));
        assert!(registry.contains("kamino-lending-market-risk"));
        assert!(registry.contains("kamino-lending-market-elevation-groups"));
        assert!(registry.contains("kamino-reserve-rewards"));
        assert!(registry.contains("kamino-reserve-debt-term"));
        assert!(registry.contains("kamino-withdraw-ticket"));
        assert!(registry.contains("kamino-scope-price"));
        assert!(registry.contains("kamino-scope-price-source"));
        assert!(registry.contains("kamino-scope-twap"));
        assert!(registry.contains("kamino-farms-reward-emissions"));
        assert!(registry.contains("kamino-farms-reward-accumulator"));
        assert!(registry.contains("kamino-farms-user-rewards"));
        assert!(registry.contains("kamino-farms-farm-config"));
        assert!(registry.contains("kamino-farms-global-config"));
        assert!(registry.contains("kamino-swap-order"));
        assert!(registry.contains("kamino-swap-global-config"));
        assert!(registry.contains("kamino-vault-state"));
        assert!(registry.contains("kamino-vault-allocation"));
        assert!(registry.contains("kamino-vault-rewards"));
        assert!(registry.contains("kamino-vault-reserve-whitelist"));
        assert!(registry.contains("kamino-liquidity-strategy-balances"));
        assert!(registry.contains("kamino-liquidity-strategy-rewards"));
        assert!(registry.contains("kamino-liquidity-strategy-guards"));

        assert!(registry.contains("whirlpool-pool-state"));
        assert!(registry.contains("whirlpools-config"));

        assert!(registry.contains("spl-token-account-balance"));
        assert!(registry.contains("spl-token-mint-supply"));

        assert!(registry.contains("pump-bonding-curve-custom"));
        assert!(registry.contains("pump-global"));

        assert!(registry.contains("pump-amm-pool-state"));
        assert!(registry.contains("pump-amm-canonical-pool"));
        assert!(registry.contains("pump-amm-global-config"));
        assert!(registry.contains("goonfi-price"));
        assert!(
            !registry.contains("goonfi-freshness"),
            "the quote stays current by keep-alive"
        );
        assert!(registry.contains("goonfi-reference-band"));
        assert!(registry.contains("goonfi-size-impact"));
        assert!(registry.contains("goonfi-vault-balance"));

        assert!(registry.contains("humidifi-price"));
        assert!(
            !registry.contains("humidifi-freshness"),
            "keep-alive republishes the HumidiFi quote"
        );
        assert!(registry.contains("humidifi-spread"));
        assert!(registry.contains("humidifi-vault-balance"));
        assert!(registry.contains("solfi-price"));
        assert!(
            !registry.contains("solfi-freshness"),
            "the oracle stays current by keep-alive"
        );
        assert!(registry.contains("solfi-size-impact"));
        assert!(registry.contains("solfi-swap-pressure"));
        assert!(registry.contains("solfi-vault-balance"));

        assert!(registry.contains("bisonfi-fair-value"));
        assert!(registry.contains("bisonfi-depth"));
        assert!(registry.contains("bisonfi-spread"));
        assert!(
            !registry.contains("bisonfi-freshness"),
            "the quote stays fresh by keep-alive"
        );

        for template_id in ["bisonfi-fair-value", "bisonfi-depth", "bisonfi-spread"] {
            let template = registry.get(template_id).expect("BisonFi template");
            assert_eq!(
                template.address,
                AccountAddress::Pubkey(String::new()),
                "BisonFi account addresses are supplied by the caller"
            );
            let imported: Vec<&str> = template
                .keep_alive
                .iter()
                .map(|import| import.template.as_str())
                .collect();
            assert_eq!(
                imported,
                ["bisonfi-quote-publication", "bisonfi-market-tick"],
                "every BisonFi template keeps its quote and the market tick alive"
            );
        }

        assert!(registry.contains("phoenix-market-move"));
        assert!(registry.contains("phoenix-oracle-price"));
        assert!(registry.contains("phoenix-trader-collateral"));

        assert!(registry.contains("openbook-v2-market-custom"));
        assert!(registry.contains("openbook-v2-open-orders"));
        assert!(registry.contains("pancakeswap-clmm-pool-state"));
        assert!(registry.contains("pancakeswap-clmm-amm-config"));
    }

    #[test]
    fn raw_layout_collection_loads_without_an_idl() {
        const OVERRIDES: &str = r#"
protocol: Example
version: v1
account_type: State
raw_layout: true
templates:
  - id: example-raw-value
    name: Override Value
    description: Override one integer in an example binary account
    address:
      type: pubkey
      value: "11111111111111111111111111111111"
    properties:
      - path: value
        offset: 8
        encoding: u64
        label: Value
        description: Example unsigned integer
"#;

        let mut registry = TemplateRegistry::default();
        registry.load_raw_layout_overrides(OVERRIDES, "example");

        let template = registry.get("example-raw-value").expect("raw template");
        assert!(template.idl.is_none());
        assert!(template.raw_layout);
        let output = template
            .materialize_raw_layout(
                &[0u8; 16],
                &HashMap::from([("value".to_string(), serde_json::json!(42))]),
                0,
            )
            .expect("materialize raw template");
        assert_eq!(u64::from_le_bytes(output[8..16].try_into().unwrap()), 42);

        let error = template
            .materialize_raw_layout(
                &[0u8; 15],
                &HashMap::from([("value".to_string(), serde_json::json!(42))]),
                0,
            )
            .expect_err("a write beyond the loaded account must be rejected");
        assert!(error.contains("exceeds the 15 byte account"), "{error}");
    }

    #[test]
    fn spl_token_templates_write_the_amount_and_the_supply_where_the_program_keeps_them() {
        use solana_program_option::COption;
        use solana_program_pack::Pack;
        use spl_token_interface::state::{Account, AccountState, Mint};

        const EXTENSION_TAIL: [u8; 5] = [2, 1, 2, 3, 4];
        let registry = TemplateRegistry::new();
        let write = |template: &str, field: &str, data: &[u8]| {
            // Studio clients send u64 values as strings.
            let values = HashMap::from([(field.to_string(), serde_json::json!("42"))]);
            let template = registry.get(template).expect("template");
            template.materialize_raw_layout(data, &values, 0).unwrap()
        };

        let mut account = vec![0; Account::LEN];
        Account {
            amount: 7,
            delegate: COption::Some(Pubkey::new_unique()),
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut account);
        account.extend(EXTENSION_TAIL);
        let written = write("spl-token-account-balance", "amount", &account);
        assert_eq!(
            Account::unpack(&written[..Account::LEN]).unwrap().amount,
            42
        );
        account[64..72].copy_from_slice(&42u64.to_le_bytes());
        assert_eq!(written, account);

        let mut mint = vec![0; Mint::LEN];
        Mint {
            mint_authority: COption::Some(Pubkey::new_unique()),
            supply: 7,
            is_initialized: true,
            ..Default::default()
        }
        .pack_into_slice(&mut mint);
        mint.extend(EXTENSION_TAIL);
        let written = write("spl-token-mint-supply", "supply", &mint);
        assert_eq!(Mint::unpack(&written[..Mint::LEN]).unwrap().supply, 42);
        mint[36..44].copy_from_slice(&42u64.to_le_bytes());
        assert_eq!(written, mint);
    }

    const KEEP_ALIVE_OVERRIDES: &str = r#"
protocol: Example
version: v1
account_type: State
raw_layout: true
keep_alive:
  - template: example-fresh
    address: { type: override }
    values: { slot: $slot, ms: $unix_ms }
templates:
  - id: example-price
    name: Price
    description: Example price
    address: { type: pubkey }
    properties:
      - { path: price, offset: 0, encoding: u64, description: Price }
  - id: example-vault
    name: Vault
    description: Example vault
    keep_alive:
      - template: example-fresh
        address: { type: input, value: oracle }
        values: { slot: $slot }
    address: { type: pubkey }
    properties:
      - { path: balance, offset: 0, encoding: u64, description: Balance }
      - { path: oracle, type: input, value_type: pubkey, description: The market's oracle }
"#;

    const KEEP_ALIVE: &str = r#"
protocol: Example
version: v1
raw_layout: true
templates:
  - id: example-fresh
    name: Fresh quote
    description: What the maker republishes
    address: { type: pubkey }
    properties:
      - { path: slot, offset: 8, encoding: u64, description: Published slot }
      - { path: ms, offset: 16, encoding: u64, description: Published time }
"#;

    fn keep_alive_registry(overrides: &str) -> TemplateRegistry {
        let mut registry = TemplateRegistry::default();
        registry.load_raw_layout_overrides(overrides, "example");
        registry.load_keep_alive(None, KEEP_ALIVE, "example");
        registry
    }

    #[test]
    fn keep_alive_templates_are_applied_but_never_listed() {
        let registry = keep_alive_registry(KEEP_ALIVE_OVERRIDES);
        registry.check_keep_alive_imports().unwrap();

        assert!(
            registry.get("example-fresh").is_some(),
            "overrides find it to apply it"
        );
        assert_eq!(registry.count(), 2, "users never pick it");
        assert!(!registry.contains("example-fresh"));
        assert!(registry.all().iter().all(|t| t.id != "example-fresh"));
        assert!(
            registry
                .by_protocol("Example")
                .iter()
                .all(|t| t.id != "example-fresh")
        );
    }

    #[test]
    fn a_keep_alive_input_is_never_written() {
        let registry = keep_alive_registry(KEEP_ALIVE_OVERRIDES);
        let instance = OverrideInstance::new(
            "example-vault".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey("11111111111111111111111111111111".to_string()),
        )
        .with_values(HashMap::from([
            ("balance".to_string(), serde_json::json!(1)),
            (
                "oracle".to_string(),
                serde_json::json!("11111111111111111111111111111111"),
            ),
        ]));
        let (values, _, _) = account_data_values(&instance, registry.get("example-vault"));
        assert_eq!(values.keys().collect::<Vec<_>>(), ["balance"]);
    }

    #[test]
    fn a_keep_alive_pda_seed_is_never_written() {
        let registry = keep_alive_registry(&KEEP_ALIVE_OVERRIDES.replace(
            "address: { type: input, value: oracle }",
            "address: { type: pda, program_id: \"11111111111111111111111111111111\", seeds: [{ type: property_ref, value: oracle }] }",
        ));
        registry.check_keep_alive_imports().unwrap();
        let instance = OverrideInstance::new(
            "example-vault".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey("11111111111111111111111111111111".to_string()),
        )
        .with_values(HashMap::from([
            ("balance".to_string(), serde_json::json!(1)),
            (
                "oracle".to_string(),
                serde_json::json!("11111111111111111111111111111111"),
            ),
        ]));
        let (values, _, _) = account_data_values(&instance, registry.get("example-vault"));
        assert_eq!(values.keys().collect::<Vec<_>>(), ["balance"]);
    }

    #[test]
    fn a_keep_alive_pda_seed_that_is_a_field_is_still_written() {
        let registry = keep_alive_registry(&KEEP_ALIVE_OVERRIDES.replace(
            "address: { type: input, value: oracle }",
            "address: { type: pda, program_id: \"11111111111111111111111111111111\", seeds: [{ type: property_ref, value: balance }] }",
        ));
        registry.check_keep_alive_imports().unwrap();
        let instance = OverrideInstance::new(
            "example-vault".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey("11111111111111111111111111111111".to_string()),
        )
        .with_values(HashMap::from([(
            "balance".to_string(),
            serde_json::json!(1),
        )]));
        let (values, _, _) = account_data_values(&instance, registry.get("example-vault"));
        assert_eq!(values.keys().collect::<Vec<_>>(), ["balance"]);
    }

    #[test]
    fn imports_the_registry_cannot_apply_are_refused() {
        let refused = |overrides: String, expected: &str| {
            let error = keep_alive_registry(&overrides)
                .check_keep_alive_imports()
                .expect_err(&overrides);
            assert!(error.contains(expected), "{error}");
        };
        refused(
            KEEP_ALIVE_OVERRIDES.replace(
                "template: example-fresh\n    address",
                "template: nowhere\n    address",
            ),
            "failed to import keep-alive 'nowhere': no keep-alive file defines it",
        );
        refused(
            KEEP_ALIVE_OVERRIDES.replace("values: { slot: $slot }", "values: { size: 1 }"),
            "it has no property 'size'",
        );
        refused(
            KEEP_ALIVE_OVERRIDES.replace("value: oracle }", "value: market }"),
            "'market' is not a pubkey input of the template",
        );
        refused(
            KEEP_ALIVE_OVERRIDES.replace("value_type: pubkey", "value_type: u64"),
            "'oracle' is not a pubkey input of the template",
        );
        refused(
            KEEP_ALIVE_OVERRIDES.replace("values: { slot: $slot }", "values: { slot: $later }"),
            "unknown placeholder",
        );
    }

    #[test]
    fn a_placeholder_on_a_slot_encoded_field_is_refused() {
        for encoding in [
            "{ slot: { lead: 0 } }",
            "{ slot_xor: { lead: 0, mask: 255 } }",
        ] {
            let mut registry = TemplateRegistry::default();
            registry.load_raw_layout_overrides(KEEP_ALIVE_OVERRIDES, "example");
            registry.load_keep_alive(
                None,
                &KEEP_ALIVE.replace(
                    "{ path: slot, offset: 8, encoding: u64",
                    &format!("{{ path: slot, offset: 8, encoding: {encoding}"),
                ),
                "example",
            );
            let error = registry.check_keep_alive_imports().unwrap_err();
            assert!(
                error.contains("'slot' is slot-encoded and already tracks the slot"),
                "{encoding}: {error}"
            );
        }
    }

    #[test]
    fn invalid_keep_alive_files_are_refused() {
        let refused = |file: String, expected: &str| {
            let error = std::panic::catch_unwind(|| {
                let mut registry = TemplateRegistry::default();
                registry.load_raw_layout_overrides(KEEP_ALIVE_OVERRIDES, "example");
                registry.load_keep_alive(None, &file, "example");
            })
            .expect_err(&file);
            let message = error.downcast_ref::<String>().cloned().unwrap_or_default();
            assert!(message.contains(expected), "{message}");
        };
        refused(
            KEEP_ALIVE.replace("id: example-fresh", "id: example-price"),
            "'example-price' is already an ID",
        );
        refused(
            KEEP_ALIVE.replace(
                "    address: { type: pubkey }",
                "    keep_alive:\n      - { template: example-fresh, address: { type: override }, values: { slot: $slot } }\n    address: { type: pubkey }",
            ),
            "'example-fresh' is a keep-alive template and cannot import keep-alive",
        );
    }

    #[test]
    fn the_bundled_registry_resolves_every_keep_alive_import() {
        TemplateRegistry::new().check_keep_alive_imports().unwrap();
    }

    #[test]
    fn raw_layout_collection_rejects_invalid_write_definitions_at_load_time() {
        fn rejected(yaml: &str, expected: &str) {
            let result = std::panic::catch_unwind(|| {
                let mut registry = TemplateRegistry::default();
                registry.load_raw_layout_overrides(yaml, "broken");
            });
            let panic = result.expect_err("invalid raw-layout collection must be rejected");
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .expect("panic message");
            assert!(
                message.contains(expected),
                "expected {expected:?} in {message:?}"
            );
        }

        rejected(
            r#"
protocol: Broken
version: v1
templates:
  - id: no-layout
    name: No layout
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties: []
"#,
            "must set raw_layout: true",
        );

        rejected(
            r#"
protocol: Broken
version: v1
raw_layout: true
templates:
  - id: no-offset
    name: No offset
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: value, encoding: u64 }
"#,
            "missing an offset",
        );

        rejected(
            r#"
protocol: Broken
version: v1
raw_layout: true
templates:
  - id: no-encoding
    name: No encoding
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: value, offset: 8 }
"#,
            "missing an encoding",
        );

        rejected(
            r#"
protocol: Broken
version: v1
raw_layout: true
templates:
  - id: overlapping
    name: Overlapping
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: first, offset: 8, encoding: u64 }
      - { path: second, offset: 12, encoding: u64 }
"#,
            "overlap",
        );

        rejected(
            r#"
protocol: Broken
version: v1
raw_layout: true
templates:
  - id: undocumented
    name: Undocumented
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: value, offset: 8, encoding: u64 }
"#,
            "must define a description",
        );

        let mut registry = TemplateRegistry::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            registry.load_raw_layout_overrides(
                r#"
protocol: Broken
version: v1
raw_layout: true
templates:
  - id: valid-sibling
    name: Valid sibling
    description: Valid alone
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: value, offset: 8, encoding: u64 }
  - id: invalid-sibling
    name: Invalid sibling
    description: Invalid
    address: { type: pubkey, value: "11111111111111111111111111111111" }
    properties:
      - { path: value, encoding: u64 }
"#,
                "broken",
            );
        }));
        assert!(
            result.is_err(),
            "invalid sibling must reject the collection"
        );
        assert_eq!(
            registry.count(),
            0,
            "validation must finish before any sibling is registered"
        );
    }

    #[test]
    fn collection_cannot_mix_an_idl_with_raw_layout() {
        const HYBRID: &str = r#"
protocol: Broken
version: v1
account_type: PriceUpdateV2
raw_layout: true
templates: []
"#;

        let result = std::panic::catch_unwind(|| {
            let mut registry = TemplateRegistry::default();
            registry.load_protocol_overrides(PYTH_V2_IDL_CONTENT, HYBRID, "hybrid");
        });
        let panic = result.expect_err("a hybrid collection must be rejected");
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .expect("panic message");
        assert!(message.contains("both an IDL and raw_layout"), "{message}");
    }

    #[test]
    fn test_jupiter_template_loads_correctly() {
        let registry = TemplateRegistry::new();

        let jupiter_template = registry
            .get("jupiter-token-ledger-override")
            .expect("Jupiter template should exist");

        assert_eq!(jupiter_template.protocol, "Jupiter");
        assert_eq!(jupiter_template.account_type, "TokenLedger");
        assert_eq!(jupiter_template.name, "Override Jupiter Token Ledger");
        assert_eq!(jupiter_template.properties.len(), 2);

        let property_paths: Vec<&str> = jupiter_template.property_paths();
        assert!(property_paths.contains(&"token_account"));
        assert!(property_paths.contains(&"amount"));
        assert!(jupiter_template.tags.contains(&"dex".to_string()));
        assert!(jupiter_template.tags.contains(&"aggregator".to_string()));
        assert!(jupiter_template.tags.contains(&"swap".to_string()));
        assert!(jupiter_template.tags.contains(&"defi".to_string()));
    }

    #[test]
    fn test_filter_by_protocol() {
        let registry = TemplateRegistry::new();

        let pyth_templates = registry.by_protocol("Pyth");
        assert_eq!(pyth_templates.len(), 2, "Should have 2 Pyth templates");

        let chainlink_templates = registry.by_protocol("Chainlink");
        assert_eq!(
            chainlink_templates.len(),
            1,
            "Should have 1 Chainlink template"
        );

        let jupiter_templates = registry.by_protocol("Jupiter");
        assert_eq!(jupiter_templates.len(), 1, "Should have 1 Jupiter template");

        let raydium_templates = registry.by_protocol("Raydium");
        assert_eq!(
            raydium_templates.len(),
            8,
            "Should have 8 Raydium templates (3 CLMM + 3 AMM v4 + 2 CPMM)"
        );

        assert_eq!(
            registry.by_protocol("GoonFi").len(),
            4,
            "Should have 4 GoonFi templates (price, band, size impact, vault)"
        );

        let meteora_templates = registry.by_protocol("Meteora");
        assert_eq!(
            meteora_templates.len(),
            3,
            "Should have 3 Meteora templates (1 DLMM + 2 DAMM v2)"
        );

        let kamino_templates = registry.by_protocol("kamino");
        assert_eq!(
            kamino_templates.len(),
            17,
            "Should have 17 Kamino Lend templates"
        );
        assert_eq!(
            registry.by_protocol("kamino-scope").len(),
            3,
            "Should have 3 Kamino Scope templates"
        );
        assert_eq!(
            registry.by_protocol("kamino-farms").len(),
            5,
            "Should have 5 Kamino Farms templates"
        );
        assert_eq!(
            registry.by_protocol("kamino-swap").len(),
            2,
            "Should have 2 Kamino Swap templates"
        );
        assert_eq!(
            registry.by_protocol("kamino-vault").len(),
            5,
            "Should have 5 Kamino Earn vault templates"
        );
        assert_eq!(
            registry.by_protocol("kamino-liquidity").len(),
            4,
            "Should have 4 Kamino Liquidity templates"
        );

        // Each Kamino-family protocol must cover the accounts worth overriding
        for (protocol, expected_accounts) in [
            (
                "kamino",
                vec!["Reserve", "Obligation", "LendingMarket", "WithdrawTicket"],
            ),
            (
                "kamino-scope",
                vec!["OraclePrices", "OracleMappings", "OracleTwaps"],
            ),
            (
                "kamino-farms",
                vec!["FarmState", "UserState", "GlobalConfig"],
            ),
            ("kamino-swap", vec!["Order", "GlobalConfig"]),
            ("kamino-vault", vec!["VaultState", "ReserveWhitelistEntry"]),
            ("kamino-liquidity", vec!["WhirlpoolStrategy"]),
        ] {
            let account_types: BTreeSet<&str> = registry
                .by_protocol(protocol)
                .iter()
                .map(|t| t.account_type.as_str())
                .collect();
            for expected in expected_accounts {
                assert!(
                    account_types.contains(expected),
                    "{} should have at least one template for the {} account",
                    protocol,
                    expected
                );
            }
        }

        let whirlpool_templates = registry.by_protocol("Whirlpool");
        assert_eq!(
            whirlpool_templates.len(),
            2,
            "Should have 2 Whirlpool templates (whirlpool-pool-state, whirlpools-config)"
        );

        let pump_templates = registry.by_protocol("Pump");
        assert_eq!(pump_templates.len(), 2, "Should have 2 Pump templates");

        let pump_swap_templates = registry.by_protocol("PumpSwap");
        assert_eq!(
            pump_swap_templates.len(),
            3,
            "Should have 3 PumpSwap templates"
        );

        assert_eq!(
            registry.by_protocol("HumidiFi").len(),
            3,
            "Should have 3 HumidiFi templates"
        );

        let phoenix_templates = registry.by_protocol("Phoenix Eternal");
        assert_eq!(
            phoenix_templates.len(),
            22,
            "Should have 22 Phoenix Eternal templates"
        );

        let openbook_templates = registry.by_protocol("OpenBook");
        assert_eq!(
            openbook_templates.len(),
            2,
            "Should have 2 OpenBook v2 templates (custom market + open orders)"
        );
        let openbook_accounts: BTreeSet<&str> = openbook_templates
            .iter()
            .map(|t| t.account_type.as_str())
            .collect();
        assert_eq!(
            openbook_accounts,
            BTreeSet::from(["Market", "OpenOrdersAccount"]),
            "OpenBook v2 templates cover the Market and OpenOrdersAccount accounts"
        );
        let pancakeswap_templates = registry.by_protocol("PancakeSwap");
        assert_eq!(
            pancakeswap_templates.len(),
            2,
            "Should have 2 PancakeSwap templates"
        );
    }

    #[test]
    fn test_filter_by_tags() {
        let registry = TemplateRegistry::new();

        let oracle_templates = registry.by_tags(&[vec!["oracle".to_string()]].concat());
        assert_eq!(
            oracle_templates.len(),
            8,
            "Should find 8 oracle templates (2 Pyth + Chainlink + 3 Kamino Scope + 1 GoonFi + 1 SolFi)"
        );

        let rewards_templates = registry.by_tags(&[vec!["rewards".to_string()]].concat());
        assert_eq!(
            rewards_templates.len(),
            5,
            "Should find 5 rewards templates (Kamino Farms)"
        );

        let dex_templates = registry.by_tags(&[vec!["dex".to_string()]].concat());
        assert_eq!(
            dex_templates.len(),
            1,
            "Should find 1 dex template (Jupiter)"
        );

        let aggregator_templates = registry.by_tags(&[vec!["aggregator".to_string()]].concat());
        assert_eq!(
            aggregator_templates.len(),
            1,
            "Should find 1 aggregator template (Jupiter)"
        );
    }

    #[test]
    fn test_clock_sensitive_tag_marks_pyth_and_every_phoenix_and_openbook_template() {
        let registry = TemplateRegistry::new();
        let tagged: Vec<&str> = registry
            .by_tags(&["clock-sensitive".to_string()])
            .iter()
            .map(|template| template.id.as_str())
            .collect();

        let phoenix = registry.by_protocol("Phoenix Eternal");
        assert!(
            !phoenix.is_empty(),
            "the Phoenix Eternal templates are registered"
        );
        let openbook = registry.by_protocol("OpenBook");
        assert!(
            !openbook.is_empty(),
            "the OpenBook v2 templates are registered"
        );
        for template in ["pyth-price-feed-v2", "pyth-core-compatible-price-feed-v2"]
            .into_iter()
            .chain(
                phoenix
                    .iter()
                    .chain(openbook.iter())
                    .map(|template| template.id.as_str()),
            )
        {
            assert!(
                tagged.contains(&template),
                "{template} must be clock-sensitive"
            );
        }
    }

    #[test]
    fn test_jupiter_idl_has_token_ledger_account() {
        let registry = TemplateRegistry::new();
        let jupiter_template = registry.get("jupiter-token-ledger-override").unwrap();
        let token_ledger = jupiter_template
            .idl()
            .accounts
            .iter()
            .find(|acc| acc.name == "TokenLedger")
            .expect("IDL should contain TokenLedger account");

        // The first 8 bytes of every TokenLedger account on mainnet.
        assert_eq!(
            token_ledger.discriminator,
            [156, 247, 9, 188, 54, 108, 85, 77]
        );
    }

    #[test]
    fn test_list_all_template_ids() {
        let registry = TemplateRegistry::new();
        let ids = registry.list_ids();

        assert!(ids.contains(&"raydium-clmm-custom".to_string()));
        assert!(ids.contains(&"raydium-amm-pool-state".to_string()));
        assert!(ids.contains(&"jupiter-token-ledger-override".to_string()));
        assert!(ids.contains(&"pyth-price-feed-v2".to_string()));
        assert!(ids.contains(&"pyth-core-compatible-price-feed-v2".to_string()));
        assert!(ids.contains(&"chainlink-data-feed".to_string()));
        assert!(ids.contains(&"meteora-dlmm-pool-state".to_string()));
        assert!(ids.contains(&"kamino-reserve-state".to_string()));
        assert!(ids.contains(&"kamino-reserve-config".to_string()));
        assert!(ids.contains(&"kamino-obligation-health".to_string()));
        assert!(ids.contains(&"kamino-obligation-positions".to_string()));
        assert!(ids.contains(&"kamino-reserve-oracle".to_string()));
        assert!(ids.contains(&"kamino-lending-market-risk".to_string()));
        assert!(ids.contains(&"kamino-scope-price".to_string()));
        assert!(ids.contains(&"kamino-farms-user-rewards".to_string()));
        assert!(ids.contains(&"whirlpool-pool-state".to_string()));
        assert!(ids.contains(&"whirlpools-config".to_string()));
        assert!(ids.contains(&"openbook-v2-market-custom".to_string()));
        assert!(ids.contains(&"openbook-v2-open-orders".to_string()));
    }

    #[test]
    fn test_raydium_clmm_custom_loads_verified_tokens() {
        let registry = TemplateRegistry::new();

        let raydium_template = registry
            .get("raydium-clmm-custom")
            .expect("Raydium CLMM custom template should exist");

        // Check that token_mint constant exists and has options from verified_tokens
        let token_mint_constant = raydium_template
            .constants
            .get("token_mint")
            .expect("token_mint constant should exist");

        // Should have many tokens loaded from verified_tokens.csv
        assert!(
            token_mint_constant.options.len() > 100,
            "Should have many verified tokens loaded, got {}",
            token_mint_constant.options.len()
        );

        // Check that common tokens are present, keyed by their mint address
        let sol_option = token_mint_constant
            .options
            .iter()
            .find(|o| o.value == "So11111111111111111111111111111111111111112")
            .expect("SOL token should be present");
        assert_eq!(
            sol_option.id, sol_option.value,
            "option ids are mint addresses so colliding symbols keep every mint"
        );

        let usdc_option = token_mint_constant
            .options
            .iter()
            .find(|o| o.value == "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v")
            .expect("USDC token should be present");
        assert_eq!(
            usdc_option.metadata.get("symbol").and_then(|v| v.as_str()),
            Some("USDC"),
            "USDC symbol should be in metadata"
        );

        // Check metadata is populated
        assert!(
            usdc_option.metadata.contains_key("symbol"),
            "Token should have symbol in metadata"
        );
        assert!(
            usdc_option.metadata.contains_key("decimals"),
            "Token should have decimals in metadata"
        );
    }

    #[test]
    fn bundled_idl_discriminators_are_unique_and_empty_only_for_raydium_amm_v4() {
        use std::collections::{BTreeMap, HashSet};

        use anchor_lang_idl::types::Idl;

        let registry = TemplateRegistry::new();
        let mut idls: BTreeMap<String, &Idl> = BTreeMap::new();
        for idl in registry.templates.values().filter_map(|t| t.idl.as_ref()) {
            idls.entry(idl.address.clone()).or_insert(idl);
        }
        assert!(
            idls.len() > 10,
            "expected every bundled protocol IDL to be registered"
        );

        for (address, idl) in idls {
            let mut seen = HashSet::new();
            for account in &idl.accounts {
                assert!(
                    account.discriminator.is_empty() || seen.insert(account.discriminator.clone()),
                    "IDL {address}: account {} repeats discriminator {:?}",
                    account.name,
                    account.discriminator
                );
                if address == "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8" {
                    assert!(
                        account.discriminator.is_empty(),
                        "Raydium AMM v4 account {} must declare no discriminator",
                        account.name
                    );
                } else {
                    assert_eq!(
                        account.discriminator.len(),
                        8,
                        "IDL {address}: account {} must carry an 8-byte Anchor discriminator",
                        account.name
                    );
                }
            }
        }
    }

    #[test]
    fn test_pyth_price_feed_pda_derivation() {
        use std::{collections::HashMap, str::FromStr};

        use solana_pubkey::Pubkey;

        // Test direct derivation first to verify the algorithm
        let program_id = Pubkey::from_str("pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT")
            .expect("Valid program ID");

        // SOL/USD feed ID (32 bytes)
        let feed_id_hex = "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d";
        let feed_id_bytes = hex::decode(feed_id_hex).expect("Valid hex");
        assert_eq!(feed_id_bytes.len(), 32, "Feed ID must be 32 bytes");

        // Shard ID 0 as u16 little-endian (2 bytes)
        let shard_id: u16 = 0;
        let shard_bytes = shard_id.to_le_bytes();

        // Derive PDA with seeds: [shard_id (u16 LE), feed_id (32 bytes)]
        let seeds: &[&[u8]] = &[&shard_bytes, &feed_id_bytes];
        let (direct_pda, _bump) = Pubkey::find_program_address(seeds, &program_id);

        println!("Direct PDA derivation:");
        println!("  Program ID: {}", program_id);
        println!("  Shard bytes (u16 LE): {:?}", shard_bytes);
        println!("  Feed ID bytes (first 8): {:?}...", &feed_id_bytes[..8]);
        println!("  Derived PDA: {}", direct_pda);

        // Expected address (verified on-chain as SOL/USD price feed)
        let expected_address =
            Pubkey::from_str("7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE").expect("Valid pubkey");

        println!("  Expected PDA: {}", expected_address);

        // Now test via the registry
        let registry = TemplateRegistry::new();
        let pyth_template = registry
            .get("pyth-price-feed-v2")
            .expect("Pyth price feed template should exist");

        let sol_feed_id = "0xef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d";

        let mut values = HashMap::new();
        values.insert(
            "feed_id".to_string(),
            serde_json::Value::String(sol_feed_id.to_string()),
        );

        let resolved_address = pyth_template
            .address
            .resolve(Some(&values))
            .expect("Should resolve PDA address");

        println!("\nRegistry PDA derivation:");
        println!("  Resolved PDA: {}", resolved_address);

        // Check if both match
        assert_eq!(
            direct_pda, resolved_address,
            "Direct and registry derivation should match"
        );

        assert_eq!(
            resolved_address, expected_address,
            "Pyth SOL/USD PDA should match expected address.\nGot: {}\nExpected: {}",
            resolved_address, expected_address
        );

        // Also verify direct derivation matches
        assert_eq!(
            direct_pda, expected_address,
            "Direct PDA derivation should match expected SOL/USD address"
        );
    }

    #[test]
    fn test_chainlink_data_feed_writes_the_round_the_sdk_reads() {
        let registry = TemplateRegistry::new();
        let template = registry.get("chainlink-data-feed").unwrap();
        assert!(template.raw_layout);
        assert_eq!(
            template.address,
            AccountAddress::Pubkey(String::new()),
            "the feed must be chosen by the caller"
        );

        let idl: anchor_lang_idl::types::Idl =
            serde_json::from_str(CHAINLINK_V1_IDL_CONTENT).unwrap();
        assert_eq!(idl.address, "HEvSKofvBgfaexv23kMabbYqxasxU3mQ4ibBMEmJWHny");
        let header_size: usize = idl
            .constants
            .iter()
            .find(|constant| constant.name == "HEADER_SIZE")
            .unwrap()
            .value
            .parse()
            .unwrap();
        assert_eq!(header_size, 192);

        // chainlink_solana::v2::read_feed_v2 reads one 48-byte round after the 8-byte
        // discriminator and the header: slot at 200, timestamp at 208, answer at 216.
        let round = 8 + header_size;
        let offsets: Vec<_> = template
            .properties
            .iter()
            .map(|property| (property.path.as_str(), property.offset.unwrap()))
            .collect();
        assert_eq!(
            offsets,
            [
                ("live.answer", round + 16),
                ("live.slot", round),
                ("live.timestamp", round + 8),
            ]
        );

        let feed = [vec![0xAB; round], vec![0xCD; 48]].concat();
        let values = HashMap::from([
            ("live.slot".to_string(), serde_json::json!(312_000_000u64)),
            (
                "live.timestamp".to_string(),
                serde_json::json!(1_761_630_000u32),
            ),
            (
                "live.answer".to_string(),
                serde_json::json!("12500000000000000000"),
            ),
        ]);
        let forged = template.materialize_raw_layout(&feed, &values, 0).unwrap();

        assert_eq!(forged.len(), 248);
        assert_eq!(&forged[..200], &feed[..200], "header bytes changed");
        assert_eq!(&forged[200..208], &312_000_000u64.to_le_bytes());
        assert_eq!(&forged[208..212], &1_761_630_000u32.to_le_bytes());
        assert_eq!(&forged[212..216], &feed[212..216]);
        assert_eq!(
            &forged[216..232],
            &12_500_000_000_000_000_000i128.to_le_bytes()
        );
        assert_eq!(&forged[232..], &feed[232..]);
    }

    #[test]
    fn test_pyth_core_compatible_price_feed_takes_a_caller_selected_account() {
        let registry = TemplateRegistry::new();
        let template = registry.get("pyth-core-compatible-price-feed-v2").unwrap();

        assert_eq!(
            template.idl().address,
            "rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp"
        );
        assert_eq!(
            template.address,
            AccountAddress::Pubkey(String::new()),
            "the price account must be chosen by the caller"
        );
        assert!(
            template.constants.is_empty(),
            "the template must not embed a feed catalog"
        );
        assert!(
            template.llm_context.as_deref().is_some_and(
                |context| context.contains("rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp")
            ),
            "the template must say which receiver owns its accounts"
        );
    }

    #[test]
    fn pyth_price_feeds_keep_their_price_published() {
        let registry = TemplateRegistry::new();
        for (id, publication) in [
            ("pyth-price-feed-v2", "pyth-price-publication"),
            (
                "pyth-core-compatible-price-feed-v2",
                "pyth-core-compatible-price-publication",
            ),
        ] {
            let template = registry.get(id).unwrap();
            let [import] = template.keep_alive.as_slice() else {
                panic!("{id} must keep its price published");
            };
            assert_eq!(import.template, publication, "{id}");
            assert_eq!(
                import.address,
                surfpool_types::KeepAliveAddress::Override,
                "{id} must keep the price account it writes published"
            );
            let mut paths: Vec<&str> = import.values.keys().map(String::as_str).collect();
            paths.sort();
            assert_eq!(
                paths,
                ["posted_slot", "price_message.publish_time"],
                "{id} must leave the scenario's price alone"
            );
            assert!(
                !registry.contains(publication),
                "{publication} is never listed"
            );
        }
    }

    #[test]
    fn test_get_pda_seed_references() {
        use surfpool_types::AccountAddress;

        // Test with Bytes32Ref seed (Pyth feed_id)
        let account_json = r#"{
            "pda": {
                "programId": "pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT",
                "seeds": [
                    {"u16Le": 0},
                    {"bytes32Ref": "feed_id"}
                ]
            }
        }"#;

        let account: AccountAddress =
            serde_json::from_str(account_json).expect("Should parse AccountAddress from JSON");

        let refs = account.get_pda_seed_references();
        assert_eq!(
            refs,
            vec!["feed_id"],
            "Should extract feed_id as PDA seed reference"
        );

        // Test with PropertyRef seed (Raydium token mints)
        let raydium_json = r#"{
            "pda": {
                "programId": "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK",
                "seeds": [
                    {"string": "pool"},
                    {"propertyRef": "token_mint_0"},
                    {"propertyRef": "token_mint_1"},
                    {"u16Be": 100}
                ]
            }
        }"#;

        let raydium_account: AccountAddress =
            serde_json::from_str(raydium_json).expect("Should parse Raydium AccountAddress");

        let raydium_refs = raydium_account.get_pda_seed_references();
        assert_eq!(
            raydium_refs,
            vec!["token_mint_0", "token_mint_1"],
            "Should extract both token mint refs"
        );

        // Test with plain Pubkey (no PDA refs)
        let pubkey_json = r#"{"pubkey": "7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE"}"#;
        let pubkey_account: AccountAddress =
            serde_json::from_str(pubkey_json).expect("Should parse Pubkey AccountAddress");

        let pubkey_refs = pubkey_account.get_pda_seed_references();
        assert!(
            pubkey_refs.is_empty(),
            "Pubkey address should have no PDA refs"
        );
    }

    #[test]
    fn test_filter_pda_refs_from_override_values() {
        use std::collections::HashMap;

        use surfpool_types::AccountAddress;

        // Simulate what happens in materialize_overrides_for_slot
        let account_json = r#"{
            "pda": {
                "programId": "pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT",
                "seeds": [
                    {"u16Le": 0},
                    {"bytes32Ref": "feed_id"}
                ]
            }
        }"#;

        let account: AccountAddress = serde_json::from_str(account_json).unwrap();

        // Values from the override instance (includes both PDA ref and account data fields)
        let mut values: HashMap<String, serde_json::Value> = HashMap::new();
        values.insert(
            "feed_id".to_string(),
            serde_json::Value::String(
                "0xef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d".to_string(),
            ),
        );
        values.insert(
            "price_message.price".to_string(),
            serde_json::json!(15000000000i64),
        );
        values.insert("price_message.conf".to_string(), serde_json::json!(100));

        // Filter out PDA refs (this is what materialize_overrides_for_slot does)
        let pda_refs = account.get_pda_seed_references();
        let account_values: HashMap<String, serde_json::Value> = values
            .iter()
            .filter(|(key, _)| !pda_refs.contains(key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        // feed_id should be filtered out, only account data fields remain
        assert!(
            !account_values.contains_key("feed_id"),
            "feed_id should be filtered out as it's a PDA seed ref"
        );
        assert!(
            account_values.contains_key("price_message.price"),
            "price_message.price should remain"
        );
        assert!(
            account_values.contains_key("price_message.conf"),
            "price_message.conf should remain"
        );
        assert_eq!(
            account_values.len(),
            2,
            "Should have 2 account data fields after filtering"
        );
    }

    #[test]
    fn test_pda_derivation_from_json_override_instance() {
        use std::str::FromStr;

        use solana_pubkey::Pubkey;
        use surfpool_types::{AccountAddress, OverrideInstance};

        // First, test AccountAddress deserialization directly
        let account_json = r#"{
            "pda": {
                "programId": "pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT",
                "seeds": [
                    {"u16Le": 0},
                    {"bytes32Ref": "feed_id"}
                ]
            }
        }"#;

        let account: AccountAddress =
            serde_json::from_str(account_json).expect("Should parse AccountAddress from JSON");
        println!("Parsed AccountAddress: {:?}", account);

        // This JSON is exactly what the LLM sends
        let json = r#"{
            "id": "550e8400-e29b-41d4-a716-446655440004",
            "templateId": "pyth-price-feed-v2",
            "values": {
                "feed_id": "0xef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d",
                "price_message.price": 11000000000
            },
            "scenarioRelativeSlot": 2,
            "label": "SOL Price Rebounds to $110",
            "enabled": true,
            "fetchBeforeUse": false,
            "account": {
                "pda": {
                    "programId": "pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT",
                    "seeds": [
                        {"u16Le": 0},
                        {"bytes32Ref": "feed_id"}
                    ]
                }
            }
        }"#;

        let override_instance: OverrideInstance =
            serde_json::from_str(json).expect("Should parse OverrideInstance from JSON");

        println!("Parsed OverrideInstance:");
        println!("  Template ID: {}", override_instance.template_id);
        println!("  Values: {:?}", override_instance.values);
        println!("  Account: {:?}", override_instance.account);

        // Resolve the PDA using the values from the override instance
        let resolved_address = override_instance
            .account
            .resolve(Some(&override_instance.values))
            .expect("Should resolve PDA address from JSON");

        println!("  Resolved PDA: {}", resolved_address);

        // Expected SOL/USD price feed address
        let expected_address =
            Pubkey::from_str("7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE").expect("Valid pubkey");

        assert_eq!(
            resolved_address, expected_address,
            "PDA from JSON should match expected SOL/USD address.\nGot: {}\nExpected: {}",
            resolved_address, expected_address
        );
    }

    /// A property that does not exist in the IDL is dropped at materialization time with only
    /// a warning, so the scenario appears to run while changing nothing.
    #[test]
    fn test_all_template_property_paths_exist_in_idl() {
        let registry = TemplateRegistry::new();
        let mut errors = Vec::new();

        let mut checked = 0usize;
        for template in registry.all() {
            // Templates for programs that publish no IDL declare their own byte offsets, so there
            // is no schema for their paths to resolve against. Raw encoding and guarded writes are
            // covered by the raw-layout unit tests in surfpool-types.
            let Some(idl) = template.idl.as_ref() else {
                continue;
            };
            for property in &template.properties {
                if !property.is_field() {
                    continue;
                }
                checked += 1;
                if let Err(e) =
                    surfpool_types::resolve_idl_type(idl, &template.account_type, &property.path)
                {
                    errors.push(format!("[{}] {}: {}", template.id, property.path, e));
                }
            }
        }

        assert!(
            errors.is_empty(),
            "{} template propert(ies) do not exist in their IDL:\n  {}",
            errors.len(),
            errors.join("\n  ")
        );
        // Without this the skip above could silently swallow every template and the test would pass
        // having resolved nothing.
        assert!(
            checked > 0,
            "no property was resolved against an IDL, so this proved nothing"
        );
    }

    #[test]
    fn test_array_index_override_path_errors() {
        use txtx_addon_kit::{indexmap::IndexMap, types::types::Value};

        use crate::surfnet::svm::apply_override_to_decoded_account;

        let mut decoded = Value::Object(IndexMap::from([(
            "deposits".to_string(),
            Value::Array(Box::new(vec![Value::Integer(1), Value::Integer(2)])),
        )]));

        assert!(
            apply_override_to_decoded_account(&mut decoded, "deposits.1", &serde_json::json!(9))
                .is_ok()
        );
        match &decoded {
            Value::Object(map) => match map.get("deposits") {
                Some(Value::Array(items)) => assert_eq!(items[1], Value::Integer(9)),
                _ => panic!("expected deposits array"),
            },
            _ => panic!("expected object"),
        }

        // out-of-bounds index
        let err =
            apply_override_to_decoded_account(&mut decoded, "deposits.7", &serde_json::json!(1))
                .expect_err("index 7 is out of bounds for a 2-element array");
        assert!(
            format!("{err}").contains("out of bounds"),
            "unexpected error: {err}"
        );

        // non-numeric segment on an array
        let err = apply_override_to_decoded_account(
            &mut decoded,
            "deposits.first",
            &serde_json::json!(1),
        )
        .expect_err("'first' is not an array index");
        assert!(
            format!("{err}").contains("zero-based array index"),
            "unexpected error: {err}"
        );

        // empty segment
        assert!(
            apply_override_to_decoded_account(&mut decoded, "deposits..0", &serde_json::json!(1))
                .is_err()
        );
    }

    /// The Scope template must default to the Main Market's prices account, since every price
    /// recipe in the docs is written against its indices.
    #[test]
    fn test_kamino_scope_template_defaults_to_the_main_market() {
        let registry = TemplateRegistry::new();
        let template = registry
            .get("kamino-scope-price")
            .expect("kamino-scope-price template should exist");
        assert_eq!(
            template.address,
            AccountAddress::Pubkey("3t4JZcueEzTbVP6kLxXrL3VpWx45jDer4eqysweBchNH".to_string())
        );
    }

    /// OpenBook v2 markets are permissionless, so a pair has many: both templates take the account
    /// from the caller, and the market template offers the oracle staleness window.
    #[test]
    fn test_openbook_v2_templates_take_the_account_from_the_caller() {
        let registry = TemplateRegistry::new();

        for (id, account_type) in [
            ("openbook-v2-market-custom", "Market"),
            ("openbook-v2-open-orders", "OpenOrdersAccount"),
        ] {
            let template = registry
                .get(id)
                .unwrap_or_else(|| panic!("template {} should exist", id));
            assert_eq!(
                template.account_type, account_type,
                "{} should target a {}",
                id, account_type
            );
            assert_eq!(
                template.address,
                AccountAddress::Pubkey(String::new()),
                "{} should let the caller pick the account",
                id
            );
        }

        let market_paths: Vec<&str> = registry
            .get("openbook-v2-market-custom")
            .unwrap()
            .properties
            .iter()
            .map(|p| p.path.as_str())
            .collect();
        assert_eq!(
            market_paths,
            [
                "maker_fee",
                "taker_fee",
                "time_expiry",
                "base_deposit_total",
                "quote_deposit_total",
                "fees_available",
                "oracle_config.max_staleness_slots",
            ],
            "the market template's fields"
        );
    }

    /// These addresses are hardcoded facts about mainnet, so guard their shape and uniqueness.
    /// A liveness check would need network access.
    #[test]
    fn test_named_kamino_reserve_templates_have_baked_addresses() {
        use std::{collections::BTreeSet, str::FromStr};

        use solana_pubkey::Pubkey;

        let registry = TemplateRegistry::new();

        const NAMED: &[&str] = &["kamino-reserve-main-sol", "kamino-reserve-main-usdc"];

        let mut addresses = BTreeSet::new();
        for id in NAMED {
            let template = registry
                .get(id)
                .unwrap_or_else(|| panic!("named reserve template {} should exist", id));

            assert_eq!(
                template.account_type, "Reserve",
                "{} should target a Reserve",
                id
            );

            let surfpool_types::AccountAddress::Pubkey(address) = &template.address else {
                panic!("{} should carry a plain pubkey address, not a PDA", id);
            };
            assert!(
                Pubkey::from_str(address).is_ok(),
                "{} has an unparseable address: {}",
                id,
                address
            );
            assert!(
                addresses.insert(address.clone()),
                "{} reuses an address already used by another named template",
                id
            );

            let paths: Vec<&str> = template.property_paths();
            for required in [
                "config.liquidation_threshold_pct",
                "liquidity.market_price_sf",
            ] {
                assert!(
                    paths.contains(&required),
                    "{} should expose {}",
                    id,
                    required
                );
            }

            // Each must point at the template that moves its price, and name its Scope index -
            // the lookup a user would otherwise do by hand.
            let context = template.llm_context.as_deref().unwrap_or_default();
            assert!(
                context.contains("kamino-scope-price"),
                "{} should point at kamino-scope-price for moving its price",
                id
            );
            assert!(
                context.contains("index"),
                "{} should name the Scope index its price comes from",
                id
            );
        }

        assert_eq!(
            addresses.len(),
            NAMED.len(),
            "all addresses must be distinct"
        );
    }

    /// A path ending on an index must resolve to the array's ELEMENT type. Resolving it to the
    /// array instead sends the value down the untyped conversion, where an all-hex base58 pubkey
    /// such as the default one is mistaken for hex and panics the request.
    #[test]
    fn test_terminal_array_index_resolves_to_the_element_type() {
        use anchor_lang_idl::types::IdlType;

        let registry = TemplateRegistry::new();
        let template = registry
            .get("kamino-scope-price-source")
            .expect("kamino-scope-price-source should exist");

        for (path, expected) in [
            ("price_info_accounts.0", IdlType::Pubkey),
            ("price_types.0", IdlType::U8),
            ("ref_price.0", IdlType::U16),
        ] {
            let resolved =
                surfpool_types::resolve_idl_type(template.idl(), &template.account_type, path)
                    .unwrap_or_else(|e| panic!("{path} should resolve: {e}"));
            assert_eq!(
                *resolved, expected,
                "{path} should resolve to its element type, not the array"
            );
        }

        // An index mid-path already worked; keep it that way.
        let obligation = registry
            .get("kamino-obligation-positions")
            .expect("kamino-obligation-positions should exist");
        let resolved = surfpool_types::resolve_idl_type(
            obligation.idl(),
            &obligation.account_type,
            "deposits.0.deposit_reserve",
        )
        .expect("deposits.0.deposit_reserve should resolve");
        assert_eq!(*resolved, IdlType::Pubkey);
    }

    /// Descriptions come from the IDL's own `docs`, or from an explicit `description` in the
    /// YAML. Studio and any LLM reading a template rely on them.
    #[test]
    fn test_every_kamino_property_has_a_description() {
        let registry = TemplateRegistry::new();
        let mut missing = Vec::new();
        let mut described = 0;

        for protocol in [
            "kamino",
            "kamino-scope",
            "kamino-farms",
            "kamino-swap",
            "kamino-vault",
            "kamino-liquidity",
        ] {
            for template in registry.by_protocol(protocol) {
                for property in &template.properties {
                    match property.description.as_deref() {
                        Some(text) if !text.trim().is_empty() => described += 1,
                        _ => missing.push(format!("{}:{}", template.id, property.path)),
                    }
                }
            }
        }

        assert!(
            missing.is_empty(),
            "{} Kamino propert(ies) have no description ({} do):\n  {}",
            missing.len(),
            described,
            missing.join("\n  ")
        );
    }

    #[test]
    fn test_every_goonfi_property_has_guidance() {
        let registry = TemplateRegistry::new();
        let mut checked = 0;
        for id in [
            "goonfi-price",
            "goonfi-reference-band",
            "goonfi-size-impact",
            "goonfi-vault-balance",
        ] {
            let template = registry
                .get(id)
                .unwrap_or_else(|| panic!("missing GoonFi template {id}"));
            assert!(template.raw_layout, "{id} must use a raw layout");
            assert!(
                template
                    .llm_context
                    .as_deref()
                    .is_some_and(|context| context.lines().count() >= 6
                        && context.contains("fetchBeforeUse")),
                "{id} needs substantive LLM guidance"
            );
            for property in &template.properties {
                assert!(
                    property
                        .description
                        .as_deref()
                        .is_some_and(|description| !description.trim().is_empty()),
                    "{id}:{} needs a property description",
                    property.path
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 28, "every shipped GoonFi property must be checked");
    }

    #[test]
    fn goonfi_templates_require_caller_selected_accounts() {
        let registry = TemplateRegistry::new();
        for template_id in [
            "goonfi-price",
            "goonfi-reference-band",
            "goonfi-size-impact",
            "goonfi-vault-balance",
        ] {
            let template = registry.get(template_id).expect("GoonFi template");
            assert_eq!(
                template.address,
                AccountAddress::Pubkey(String::new()),
                "{template_id} must require an explicit target account"
            );
            assert!(
                template.constants.is_empty(),
                "{template_id} must not embed a backend account catalog"
            );
            assert!(
                template.llm_context.as_deref().is_some_and(
                    |context| context.contains("goonuddtQRrWqqn5nFyczVKaie28f3kDkHWkHtURSLE")
                ),
                "{template_id} must say how to find its account on the program"
            );
            let [import] = template.keep_alive.as_slice() else {
                panic!("{template_id} must keep its market's oracle alive");
            };
            assert_eq!(import.template, "goonfi-quote-publication");
            let expected = if template_id == "goonfi-price" {
                surfpool_types::KeepAliveAddress::Override
            } else {
                surfpool_types::KeepAliveAddress::Input("oracle".to_string())
            };
            assert_eq!(
                import.address, expected,
                "{template_id} keeps alive the oracle it writes or the one it is given"
            );
        }
    }

    #[test]
    fn test_every_humidifi_property_has_guidance() {
        let registry = TemplateRegistry::new();
        let mut checked = 0;
        for id in [
            "humidifi-price",
            "humidifi-spread",
            "humidifi-vault-balance",
        ] {
            let template = registry
                .get(id)
                .unwrap_or_else(|| panic!("missing HumidiFi template {id}"));
            assert!(template.raw_layout, "{id} must use a raw layout");
            assert!(
                template
                    .llm_context
                    .as_deref()
                    .is_some_and(|context| context.lines().count() >= 6
                        && context.contains("fetchBeforeUse: true")),
                "{id} needs substantive LLM guidance"
            );
            for property in &template.properties {
                assert!(
                    property
                        .description
                        .as_deref()
                        .is_some_and(|description| !description.trim().is_empty()),
                    "{id}:{} needs a property description",
                    property.path
                );
                checked += 1;
            }
        }
        assert_eq!(
            checked, 7,
            "every shipped HumidiFi property must be checked"
        );
    }

    #[test]
    fn humidifi_templates_require_caller_selected_accounts() {
        let registry = TemplateRegistry::new();
        for template_id in [
            "humidifi-price",
            "humidifi-spread",
            "humidifi-vault-balance",
        ] {
            let template = registry.get(template_id).expect("HumidiFi template");
            assert_eq!(
                template.address,
                AccountAddress::Pubkey(String::new()),
                "{template_id} must require an explicit target account"
            );
            assert!(
                template.constants.is_empty(),
                "{template_id} must not embed a backend account catalog"
            );
            assert!(
                template.llm_context.as_deref().is_some_and(
                    |context| context.contains("9H6tua7jkLhdm3w8BvgpTn5LZNU7g4ZynDmCiNN3q6Rp")
                ),
                "{template_id} must name the program its account belongs to"
            );
            let [import] = template.keep_alive.as_slice() else {
                panic!("{template_id} must keep its market quoting");
            };
            assert_eq!(import.template, "humidifi-quote-publication");
            let expected = if template_id == "humidifi-vault-balance" {
                surfpool_types::KeepAliveAddress::Input("market".to_string())
            } else {
                surfpool_types::KeepAliveAddress::Override
            };
            assert_eq!(import.address, expected, "{template_id}");
        }
    }

    #[test]
    fn test_every_solfi_property_has_guidance() {
        let registry = TemplateRegistry::new();
        let mut checked = 0;
        for id in [
            "solfi-price",
            "solfi-size-impact",
            "solfi-swap-pressure",
            "solfi-vault-balance",
        ] {
            let template = registry
                .get(id)
                .unwrap_or_else(|| panic!("missing SolFi template {id}"));
            assert!(template.raw_layout, "{id} must use a raw layout");
            assert!(
                template
                    .llm_context
                    .as_deref()
                    .is_some_and(|context| context.lines().count() >= 6),
                "{id} needs substantive LLM guidance"
            );
            for property in &template.properties {
                assert!(
                    property
                        .description
                        .as_deref()
                        .is_some_and(|description| !description.trim().is_empty()),
                    "{id}:{} needs a property description",
                    property.path
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 27, "every shipped SolFi property must be checked");
    }

    #[test]
    fn solfi_templates_require_caller_selected_accounts() {
        let registry = TemplateRegistry::new();
        for template_id in [
            "solfi-price",
            "solfi-size-impact",
            "solfi-swap-pressure",
            "solfi-vault-balance",
        ] {
            let template = registry.get(template_id).expect("SolFi template");
            assert_eq!(
                template.address,
                surfpool_types::AccountAddress::Pubkey(String::new()),
                "{template_id} must require an explicit target account"
            );
            assert!(
                template.constants.is_empty(),
                "{template_id} must not embed a backend account catalog"
            );
            assert!(
                template.llm_context.as_deref().is_some_and(
                    |context| context.contains("SV2EYYJyRz2YhfXwXnhNAevDEui5Q6yrfyo13WtupPF")
                ),
                "{template_id} must explain how to discover its target account"
            );
            let [import] = template.keep_alive.as_slice() else {
                panic!("{template_id} must keep its market's oracle alive");
            };
            assert_eq!(import.template, "solfi-oracle-publication");
            let expected = if template_id == "solfi-price" {
                surfpool_types::KeepAliveAddress::Override
            } else {
                surfpool_types::KeepAliveAddress::Input("oracle".to_string())
            };
            assert_eq!(
                import.address, expected,
                "{template_id} keeps alive the oracle it writes or the one it is given"
            );
        }
    }

    #[test]
    fn meteora_templates_expose_the_economic_levers() {
        let registry = TemplateRegistry::new();

        let template = registry
            .get("meteora-dlmm-pool-state")
            .expect("meteora-dlmm-pool-state should exist");
        assert_eq!(template.account_type, "LbPair");
        assert!(
            !template.properties.iter().any(|p| p.path == "bin_step"),
            "bin_step must not be exposed as a property"
        );
        // A price shock writes the same bin id into both, so they must share a type.
        for path in ["active_id", "v_parameters.index_reference"] {
            assert!(
                template.properties.iter().any(|p| p.path == path),
                "{path} must be exposed as a property"
            );
            let resolved =
                surfpool_types::resolve_idl_type(template.idl(), &template.account_type, path)
                    .unwrap_or_else(|e| panic!("{path} should resolve: {e}"));
            assert_eq!(*resolved, anchor_lang_idl::types::IdlType::I32);
        }

        let damm = registry
            .get("meteora-damm-v2-pool-state")
            .expect("meteora-damm-v2-pool-state should exist");
        assert_eq!(damm.account_type, "Pool");

        let damm_fees = registry
            .get("meteora-damm-v2-pool-fees")
            .expect("meteora-damm-v2-pool-fees should exist");
        assert_eq!(damm_fees.account_type, "Pool");
        let path = "pool_fees.base_fee.base_fee_info.data";
        let resolved =
            surfpool_types::resolve_idl_type(damm_fees.idl(), &damm_fees.account_type, path)
                .unwrap_or_else(|e| panic!("{path} should resolve: {e}"));
        assert_eq!(
            *resolved,
            anchor_lang_idl::types::IdlType::Array(
                Box::new(anchor_lang_idl::types::IdlType::U8),
                anchor_lang_idl::types::IdlArrayLen::Value(32),
            )
        );

        for property in template
            .properties
            .iter()
            .chain(&damm.properties)
            .chain(&damm_fees.properties)
        {
            assert!(
                property
                    .label
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{} has no label",
                property.path
            );
            assert!(
                property
                    .description
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{} has no description",
                property.path
            );
        }
    }

    #[test]
    fn every_whirlpool_property_has_a_label_and_description() {
        let registry = TemplateRegistry::new();
        let mut missing = Vec::new();

        for template in registry.by_protocol("Whirlpool") {
            for property in &template.properties {
                if property.label.is_none() {
                    missing.push(format!("{}:{} missing label", template.id, property.path));
                }
                match property.description.as_deref() {
                    Some(text) if !text.trim().is_empty() => {}
                    _ => missing.push(format!(
                        "{}:{} missing description",
                        template.id, property.path
                    )),
                }
            }
        }

        assert!(missing.is_empty(), "{}", missing.join("\n  "));
    }

    #[test]
    fn whirlpools_config_address_is_the_singleton() {
        let registry = TemplateRegistry::new();
        let template = registry
            .get("whirlpools-config")
            .expect("whirlpools-config template should exist");
        assert_eq!(template.account_type, "WhirlpoolsConfig");
        assert_eq!(
            template.address,
            AccountAddress::Pubkey("2LecshUwdy9xi7meFgHtFJQNSKk4KdTrcpvaB56dP2NQ".to_string())
        );
    }
}
