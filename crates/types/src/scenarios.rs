use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use solana_clock::Slot;
use solana_pubkey::Pubkey;
use uuid::Uuid;

use crate::Idl;

// ========================================
// Constants Types (for UI comboboxes and LLM choices)
// ========================================

/// A single option within a constant definition
/// Used to define selectable values like AMM configs or well-known tokens
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstantOption {
    /// Unique identifier for this option (e.g., "standard", "sol", "usdc")
    pub id: String,
    /// Human-readable label shown in UI (e.g., "Standard (25 bps)", "SOL (Wrapped)")
    pub label: String,
    /// Description explaining when to use this option
    #[serde(default)]
    pub description: Option<String>,
    /// The actual value (typically a pubkey string)
    pub value: String,
    /// Additional metadata for context (e.g., decimals, tick_spacing, fee rates)
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

/// A constant definition containing multiple selectable options
/// Used to define things like AMM fee tiers, well-known tokens, etc.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstantDefinition {
    /// Human-readable label for this constant type (e.g., "Fee Tier", "Token")
    pub label: String,
    /// Description of what this constant represents
    #[serde(default)]
    pub description: Option<String>,
    /// The available options to choose from
    pub options: Vec<ConstantOption>,
}

impl ConstantDefinition {
    /// Get an option by its ID
    pub fn get_option(&self, id: &str) -> Option<&ConstantOption> {
        self.options.iter().find(|o| o.id == id)
    }

    /// Get the value for an option by ID
    pub fn get_value(&self, id: &str) -> Option<&str> {
        self.get_option(id).map(|o| o.value.as_str())
    }
}

// ========================================
// Core Scenarios Types
// ========================================

/// Defines how an account address should be determined
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[doc = "Defines how an account address should be determined"]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub enum AccountAddress {
    /// A specific public key
    #[doc = "A specific public key"]
    Pubkey(String),
    /// A Program Derived Address with seeds
    #[doc = "A Program Derived Address with seeds"]
    #[serde(rename_all = "camelCase")]
    Pda {
        program_id: String,
        seeds: Vec<PdaSeed>,
    },
}

/// Seeds used for PDA derivation
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[doc = "Seeds used for PDA derivation"]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub enum PdaSeed {
    Pubkey(String),
    String(String),
    Bytes(Vec<u8>),
    /// Reference to a property value
    PropertyRef(String),
    /// A u16 value converted to big-endian bytes (useful for config indices)
    U16Be(u16),
    /// Reference to a property that should be converted to u16 big-endian bytes
    U16BeRef(String),
    /// A u16 value converted to little-endian bytes (useful for Pyth shard IDs)
    U16Le(u16),
    /// Reference to a property that's a 32-byte hex string (e.g., Pyth feed ID)
    Bytes32Ref(String),
    /// A nested PDA derivation - derives a PDA from inner seeds and uses it as the seed
    #[serde(rename_all = "camelCase")]
    DerivedPda {
        program_id: String,
        seeds: Vec<PdaSeed>,
    },
}

impl PdaSeed {
    /// Convert a seed to bytes, optionally using values for PropertyRef resolution
    pub fn to_bytes(&self, values: Option<&HashMap<String, serde_json::Value>>) -> Option<Vec<u8>> {
        match self {
            PdaSeed::Pubkey(pk_str) => Pubkey::from_str(pk_str)
                .ok()
                .map(|pk| pk.to_bytes().to_vec()),
            PdaSeed::String(s) => Some(s.as_bytes().to_vec()),
            PdaSeed::Bytes(b) => Some(b.clone()),
            PdaSeed::PropertyRef(prop) => {
                values?.get(prop).and_then(|v| {
                    // Handle string values (could be pubkey or raw string)
                    if let Some(s) = v.as_str() {
                        if let Ok(pk) = Pubkey::from_str(s) {
                            return Some(pk.to_bytes().to_vec());
                        }
                        return Some(s.as_bytes().to_vec());
                    }
                    // Handle numeric values (u64)
                    if let Some(n) = v.as_u64() {
                        return Some(n.to_le_bytes().to_vec());
                    }
                    None
                })
            }
            PdaSeed::U16Be(n) => Some(n.to_be_bytes().to_vec()),
            PdaSeed::U16BeRef(prop) => values?.get(prop).and_then(|v| {
                let index = match v {
                    serde_json::Value::String(s) => s.parse::<u16>().ok()?,
                    _ => u16::try_from(v.as_u64()?).ok()?,
                };
                Some(index.to_be_bytes().to_vec())
            }),
            PdaSeed::U16Le(n) => Some(n.to_le_bytes().to_vec()),
            PdaSeed::Bytes32Ref(prop) => {
                values?.get(prop).and_then(|v| {
                    // Handle hex string values (e.g., "0xef0d8b6f..." for Pyth feed IDs)
                    if let Some(s) = v.as_str() {
                        // Remove 0x prefix if present
                        let hex_str = s.strip_prefix("0x").unwrap_or(s);
                        // Parse as 32-byte hex
                        if let Ok(bytes) = hex::decode(hex_str) {
                            if bytes.len() == 32 {
                                return Some(bytes);
                            }
                        }
                    }
                    None
                })
            }
            PdaSeed::DerivedPda { program_id, seeds } => {
                // Derive a nested PDA and use its pubkey as the seed
                let program_pubkey = Pubkey::from_str(program_id).ok()?;

                // Convert inner seeds to bytes
                let seed_bytes: Vec<Vec<u8>> = seeds
                    .iter()
                    .filter_map(|seed| seed.to_bytes(values))
                    .collect();

                // Ensure all seeds were converted successfully
                if seed_bytes.len() != seeds.len() {
                    return None;
                }

                // Create seed slices for find_program_address
                let seed_slices: Vec<&[u8]> = seed_bytes.iter().map(|s| s.as_slice()).collect();

                // Derive the nested PDA
                let (pda, _bump) = Pubkey::find_program_address(&seed_slices, &program_pubkey);
                Some(pda.to_bytes().to_vec())
            }
        }
    }
}

impl AccountAddress {
    /// Resolve the account address to a Pubkey
    /// For PDA addresses, this derives the address from the program_id and seeds
    /// For PropertyRef seeds, values map is used to resolve the reference
    pub fn resolve(&self, values: Option<&HashMap<String, serde_json::Value>>) -> Option<Pubkey> {
        match self {
            AccountAddress::Pubkey(pubkey_str) => Pubkey::from_str(pubkey_str).ok(),
            AccountAddress::Pda { program_id, seeds } => {
                let program_pubkey = Pubkey::from_str(program_id).ok()?;

                // Convert all seeds to bytes
                let seed_bytes: Vec<Vec<u8>> = seeds
                    .iter()
                    .filter_map(|seed| seed.to_bytes(values))
                    .collect();

                // Ensure all seeds were converted successfully
                if seed_bytes.len() != seeds.len() {
                    return None;
                }

                // Create seed slices for find_program_address
                let seed_slices: Vec<&[u8]> = seed_bytes.iter().map(|s| s.as_slice()).collect();

                // Derive the PDA
                let (pda, _bump) = Pubkey::find_program_address(&seed_slices, &program_pubkey);
                Some(pda)
            }
        }
    }

    /// Resolve the account address to a Pubkey without any values for PropertyRef
    /// This is a convenience method when no PropertyRef seeds are expected
    pub fn resolve_simple(&self) -> Option<Pubkey> {
        self.resolve(None)
    }

    /// Get the names of values that are referenced by PDA seeds
    /// These should be filtered out when applying account data overrides
    /// since they're only used for address derivation, not account data modification
    pub fn get_pda_seed_references(&self) -> Vec<String> {
        match self {
            AccountAddress::Pubkey(_) => vec![],
            AccountAddress::Pda { seeds, .. } => {
                let mut refs = Vec::new();
                Self::collect_seed_references(seeds, &mut refs);
                refs
            }
        }
    }

    /// Recursively collect property references from seeds
    fn collect_seed_references(seeds: &[PdaSeed], refs: &mut Vec<String>) {
        for seed in seeds {
            match seed {
                PdaSeed::PropertyRef(name) => refs.push(name.clone()),
                PdaSeed::U16BeRef(name) => refs.push(name.clone()),
                PdaSeed::Bytes32Ref(name) => refs.push(name.clone()),
                PdaSeed::DerivedPda { seeds: inner, .. } => {
                    Self::collect_seed_references(inner, refs);
                }
                _ => {}
            }
        }
    }
}

/// The type of a property - determines how it's rendered in the UI
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PropertyKind {
    /// A regular field from the IDL (default behavior)
    #[default]
    Field,
    /// A reference to a constant definition (renders as dropdown/combobox in UI)
    ConstantRef,
    /// Options fetched live from an MCP tool (renders as a dropdown whose entries are
    /// pulled from a running surfnet, so the catalog is never hardcoded)
    DynamicRef {
        /// The MCP tool whose result supplies the dropdown options
        source: String,
    },
    /// A value the protocol's own writer reads that is not a field of the account's IDL type,
    /// such as a Phoenix market's target mark ticks
    Input {
        /// The value's IDL type, which UIs render the input from
        value_type: anchor_lang_idl::types::IdlType,
    },
}

impl PropertyKind {
    /// Maps a YAML `type` string, defaulting to a field. A dynamic_ref needs its `source` and an
    /// input its `value_type`.
    pub fn from_yaml(
        kind: Option<&str>,
        source: Option<String>,
        value_type: Option<anchor_lang_idl::types::IdlType>,
    ) -> Result<Self, String> {
        match kind {
            Some("constant_ref") => Ok(Self::ConstantRef),
            Some("dynamic_ref") => source
                .map(|source| Self::DynamicRef { source })
                .ok_or_else(|| "a dynamic_ref needs a source".to_string()),
            Some("input") => value_type
                .map(|value_type| Self::Input { value_type })
                .ok_or_else(|| "an input needs a value_type".to_string()),
            _ => Ok(Self::Field),
        }
    }
}

/// Defines a property in a template with full metadata
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Property {
    /// The path to the field in the IDL (e.g., "liquidity", "fees.swap_fee_numerator")
    pub path: String,
    /// The type of property - determines rendering behavior
    #[serde(flatten)]
    pub kind: PropertyKind,
    /// Human-readable label for the UI (optional, defaults to path)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Description of the field (optional, can come from IDL)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// For constant_ref type: the name of the constant definition to use
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<String>,
    /// Raw-layout only: byte offset of this field within the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Raw-layout only: how this field's bytes are produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<RawEncoding>,
}

impl Property {
    /// Create a new field property
    pub fn field(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: PropertyKind::Field,
            label: None,
            description: None,
            constant: None,
            offset: None,
            encoding: None,
        }
    }

    /// Create a new constant_ref property
    pub fn constant_ref(path: impl Into<String>, constant: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: PropertyKind::ConstantRef,
            label: None,
            description: None,
            constant: Some(constant.into()),
            offset: None,
            encoding: None,
        }
    }

    /// Check if this is a field of the account's IDL type
    pub fn is_field(&self) -> bool {
        matches!(self.kind, PropertyKind::Field)
    }

    /// Check if this is a constant reference
    pub fn is_constant_ref(&self) -> bool {
        matches!(self.kind, PropertyKind::ConstantRef)
    }

    /// Check if this is a dynamic reference
    pub fn is_dynamic_ref(&self) -> bool {
        matches!(self.kind, PropertyKind::DynamicRef { .. })
    }

    /// Get the constant name if this is a constant reference
    pub fn constant_name(&self) -> Option<&str> {
        self.constant.as_deref()
    }

    /// Get the source tool name if this is a dynamic reference
    pub fn source_name(&self) -> Option<&str> {
        match &self.kind {
            PropertyKind::DynamicRef { source } => Some(source),
            _ => None,
        }
    }

    /// Get the display label (falls back to path if no label set)
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.path)
    }
}

/// Legacy tagged property representation.
///
/// Use [`Property`] for new code. This type remains deserializable for callers
/// that still send the old tagged JSON shape, such as
/// `{"type":"field","name":"price"}`.
#[deprecated(
    since = "1.5.0",
    note = "use Property; PropertyType remains only for legacy tagged JSON compatibility"
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum PropertyType {
    /// A regular field from the IDL (default behavior)
    Field { name: String },
    /// A reference to a constant definition (renders as combobox in UI)
    ConstantRef { name: String, constant: String },
}

#[allow(deprecated)]
impl PropertyType {
    /// Get the property name regardless of type
    pub fn name(&self) -> &str {
        match self {
            PropertyType::Field { name } => name,
            PropertyType::ConstantRef { name, .. } => name,
        }
    }

    /// Check if this is a constant reference
    pub fn is_constant_ref(&self) -> bool {
        matches!(self, PropertyType::ConstantRef { .. })
    }

    /// Get the constant name if this is a constant reference
    pub fn constant_name(&self) -> Option<&str> {
        match self {
            PropertyType::ConstantRef { constant, .. } => Some(constant),
            _ => None,
        }
    }
}

#[allow(deprecated)]
impl From<PropertyType> for Property {
    fn from(pt: PropertyType) -> Self {
        match pt {
            PropertyType::Field { name } => Property::field(name),
            PropertyType::ConstantRef { name, constant } => Property::constant_ref(name, constant),
        }
    }
}

/// Identity of a versioned raw account. Guards do not infer layout compatibility:
/// each accepted version must have independent fixture or program evidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawLayoutGuard {
    pub size: u32,
    pub tag_offset: u32,
    pub tag: Vec<u8>,
    pub version_offset: u32,
    pub versions: Vec<u64>,
}

impl RawLayoutGuard {
    pub fn validate(&self) -> Result<(), String> {
        // These bounds cover account discriminators and small explicit schema
        // histories while refusing oversized caller-supplied guard tables.
        const TAG_BYTES_MAX: usize = 32;
        const VERSIONS_MAX: usize = 16;
        const ACCOUNT_BYTES_MAX: u32 = 128 * 1024;
        if self.size == 0
            || self.size > ACCOUNT_BYTES_MAX
            || self.tag.is_empty()
            || self.tag.len() > TAG_BYTES_MAX
            || self.versions.is_empty()
            || self.versions.len() > VERSIONS_MAX
        {
            return Err("raw-layout guard exceeds size, tag or version bounds".into());
        }
        let tag_end = self
            .tag_offset
            .checked_add(u32::try_from(self.tag.len()).expect("bounded tag"));
        let version_end = self.version_offset.checked_add(8);
        if tag_end.is_none_or(|end| end > self.size)
            || version_end.is_none_or(|end| end > self.size)
        {
            return Err("raw-layout guard field exceeds account size".into());
        }
        for (index, version) in self.versions.iter().enumerate() {
            if self.versions[..index].contains(version) {
                return Err("raw-layout guard repeats a schema version".into());
            }
        }
        Ok(())
    }

    pub fn check(&self, data: &[u8]) -> Result<(), String> {
        self.validate()?;
        if data.len() != self.size as usize {
            return Err(format!(
                "raw-layout guard expected {} bytes, got {}",
                self.size,
                data.len()
            ));
        }
        let tag_offset = self.tag_offset as usize;
        if data[tag_offset..tag_offset + self.tag.len()] != self.tag {
            return Err("raw-layout guard account tag mismatch".into());
        }
        let offset = self.version_offset as usize;
        let version = u64::from_le_bytes(
            data[offset..offset + 8]
                .try_into()
                .expect("validated guard bounds"),
        );
        if !self.versions.contains(&version) {
            return Err(format!("raw-layout guard unsupported schema {version}"));
        }
        assert_eq!(data.len(), self.size as usize);
        assert!(self.versions.contains(&version));
        Ok(())
    }
}

/// A reusable template for creating account overrides
/// Values are mapped directly to IDL fields using dot notation (e.g., "agg.price", "expo")
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverrideTemplate {
    /// Unique identifier for the template
    pub id: String,
    /// Human-readable name
    pub name: String,
    /// Description of what this template does
    pub description: String,
    /// Protocol this template is for (e.g., "Pyth", "Chainlink")
    pub protocol: String,
    /// IDL for the account structure - defines all available fields and types.
    ///
    /// `None` for programs that publish no IDL and are written through `raw_layout` instead. Those
    /// templates cannot use the IDL write path at all, so there is nothing to reconstruct here.
    pub idl: Option<Idl>,
    /// How to determine the account address
    pub address: AccountAddress,
    /// Account type name from the IDL (e.g., "PriceAccount")
    /// This specifies which account struct in the IDL to use
    pub account_type: String,
    /// List of editable properties with full metadata
    pub properties: Vec<Property>,
    /// Protocol-specific constants (e.g., AMM configs, well-known tokens)
    #[serde(default)]
    pub constants: HashMap<String, ConstantDefinition>,
    /// Tags for categorization and search
    pub tags: Vec<String>,
    /// Optional context/instructions specifically for LLMs using this template
    /// This helps LLMs understand how to correctly use the template
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_context: Option<String>,
    /// Whether the override engine writes bytes at each property's offset instead of decoding and
    /// re-encoding through an IDL.
    #[serde(default)]
    pub raw_layout: bool,
    /// Optional fixed-layout identity checked before and after raw byte writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_layout_guard: Option<RawLayoutGuard>,
    /// Keep-alive templates the surfnet applies every slot, from the slot an override of this
    /// template plays until the network is reset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_alive: Vec<KeepAliveImport>,
}

impl OverrideTemplate {
    /// The IDL this template was built from.
    ///
    /// Panics for templates that have none - those belong to programs that publish no IDL and are
    /// written through `raw_layout`. Callers that may legitimately see either must match on the
    /// field instead of calling this.
    pub fn idl(&self) -> &Idl {
        self.idl.as_ref().unwrap_or_else(|| {
            panic!(
                "template {} has no IDL; it is written through raw_layout",
                self.id
            )
        })
    }

    pub fn new(
        id: String,
        name: String,
        description: String,
        protocol: String,
        idl: Idl,
        address: AccountAddress,
        properties: Vec<Property>,
        account_type: String,
    ) -> Self {
        Self {
            id,
            name,
            description,
            protocol,
            idl: Some(idl),
            address,
            account_type,
            properties,
            constants: HashMap::new(),
            tags: Vec::new(),
            llm_context: None,
            raw_layout: false,
            raw_layout_guard: None,
            keep_alive: Vec::new(),
        }
    }

    /// Get a constant definition by name
    pub fn get_constant(&self, name: &str) -> Option<&ConstantDefinition> {
        self.constants.get(name)
    }

    /// Check if a property is a constant reference
    pub fn is_property_constant_ref(&self, property_name: &str) -> bool {
        self.properties
            .iter()
            .any(|p| p.path == property_name && p.is_constant_ref())
    }

    /// Get the constant definition for a property if it's a constant reference
    pub fn get_property_constant(&self, property_name: &str) -> Option<&ConstantDefinition> {
        self.properties
            .iter()
            .find(|p| p.path == property_name)
            .and_then(|p| p.constant_name())
            .and_then(|const_name| self.constants.get(const_name))
    }

    /// Get a property by its path
    pub fn get_property(&self, path: &str) -> Option<&Property> {
        self.properties.iter().find(|p| p.path == path)
    }

    /// Get the list of property paths (for backward compatibility)
    pub fn property_paths(&self) -> Vec<&str> {
        self.properties.iter().map(|p| p.path.as_str()).collect()
    }
}

/// A concrete instance of an override template with specific values
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct OverrideInstance {
    /// Unique identifier for this instance (UUID v4)
    #[schemars(description = "Unique identifier for this instance (UUID v4 format)")]
    pub id: String,
    /// Reference to the template being used - MUST match a template id from get_override_templates
    #[schemars(
        description = "Template ID from get_override_templates (e.g., 'raydium-clmm-custom', 'kamino-obligation-health')"
    )]
    pub template_id: String,
    /// Values for the template properties as a JSON object (NOT a string)
    #[schemars(
        description = "JSON object mapping property names to values. Keys must be from template.properties. Example: {\"liquidity\": 1000000, \"sqrt_price_x64\": 18446744073709551616}"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, unknown>"))]
    pub values: HashMap<String, serde_json::Value>,
    /// Slot offset from the scenario's base slot (0 = the base slot itself, by default the next
    /// slot the surfnet produces; a slot lasts the surfnet's configured slot time, 250ms by default)
    #[schemars(
        description = "Slot offset from the scenario's base slot (integer, e.g., 1, 2, 3). Each slot lasts the surfnet's configured slot time (250ms by default)."
    )]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint"))]
    pub scenario_relative_slot: Slot,
    /// Optional human-readable label for this instance
    #[schemars(description = "Human-readable label describing what this override does")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub label: Option<String>,
    /// Whether this override is enabled
    #[schemars(description = "Whether this override is active (true/false)")]
    pub enabled: bool,
    /// Whether to fetch fresh account data just before transaction execution
    #[schemars(
        description = "If true, fetches fresh account data from mainnet before applying override"
    )]
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<bool>", optional))]
    pub fetch_before_use: bool,
    /// Keep-alive for the account this override writes. Absent, the template's keep-alive applies;
    /// `[]` turns it off. Only `[]` is supported: any other value acts as if the field were absent.
    #[schemars(
        description = "Optional. Omit it to keep the template's keep-alive. [] turns keep-alive off for the account this override writes, from this slot on, including keep-alive that earlier overrides started. Only [] is supported; any other value acts as if the field were absent"
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(type = "unknown", optional))]
    pub keep_alive: Option<serde_json::Value>,
    /// Account address to override - use pubkey for known addresses or pda for derived addresses
    #[schemars(
        description = "Account address: either {\"pubkey\": \"base58_address\"} or {\"pda\": {\"programId\": \"...\", \"seeds\": [...]}}"
    )]
    pub account: AccountAddress,
}

impl OverrideInstance {
    pub fn new(template_id: String, scenario_relative_slot: Slot, account: AccountAddress) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            template_id,
            values: HashMap::new(),
            scenario_relative_slot,
            label: None,
            enabled: true,
            fetch_before_use: false,
            keep_alive: None,
            account,
        }
    }

    /// Whether this override turns keep-alive off for the account it writes.
    pub fn turns_keep_alive_off(&self) -> bool {
        self.keep_alive
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    }

    pub fn with_values(mut self, values: HashMap<String, serde_json::Value>) -> Self {
        self.values = values;
        self
    }

    pub fn with_label(mut self, label: String) -> Self {
        self.label = Some(label);
        self
    }
}

/// A scenario containing a timeline of overrides
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct Scenario {
    /// Unique identifier for the scenario (UUID v4 format)
    #[schemars(
        description = "Unique identifier for the scenario (UUID v4 format, e.g., '550e8400-e29b-41d4-a716-446655440000')"
    )]
    pub id: String,
    /// Human-readable name
    #[schemars(description = "Human-readable name for the scenario")]
    pub name: String,
    /// Description of this scenario
    #[schemars(description = "Description of what this scenario does")]
    pub description: String,
    /// List of override instances in this scenario - MUST be an array, NOT a string
    #[schemars(
        description = "Array of override instances. IMPORTANT: This must be a JSON array [], not a JSON string. Each element is an OverrideInstance object."
    )]
    pub overrides: Vec<OverrideInstance>,
    /// Tags for categorization
    #[schemars(
        description = "Array of string tags for categorization (e.g., ['liquidation', 'arbitrage'])"
    )]
    pub tags: Vec<String>,
    /// Scripts that run while the scenario plays, each over its own interval of slots.
    #[schemars(
        description = "Optional Lua scripts called once per slot, which read the chain and queue overrides. Leave this out unless the scenario must react to what transactions do: fixed changes belong in `overrides`."
    )]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(as = "Option<Vec<ScenarioScript>>", optional)
    )]
    pub scripts: Vec<ScenarioScript>,
}

impl Scenario {
    pub fn new(name: String, description: String) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name,
            description,
            overrides: Vec::new(),
            tags: Vec::new(),
            scripts: Vec::new(),
        }
    }

    pub fn add_override(&mut self, override_instance: OverrideInstance) {
        self.overrides.push(override_instance);
        // Sort by slot for efficient lookup
        self.overrides.sort_by_key(|o| o.scenario_relative_slot);
    }

    pub fn remove_override(&mut self, override_id: &str) {
        self.overrides.retain(|o| o.id != override_id);
    }

    pub fn get_overrides_for_slot(&self, slot: Slot) -> Vec<&OverrideInstance> {
        self.overrides
            .iter()
            .filter(|o| o.enabled && o.scenario_relative_slot == slot)
            .collect()
    }
}

/// A script of a [`Scenario`]: Lua source whose `on_slot(ctx)` function runs once per slot, after
/// the slot's block is confirmed and before the slot's scheduled overrides are applied. Unlike
/// the scenario's overrides, which are fixed when it is registered, a script reads the chain as
/// transactions left it and decides what to override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct ScenarioScript {
    /// Unique identifier; a script registered with an id already in use replaces that script.
    #[schemars(description = "Unique identifier; a script with an id already in use replaces it")]
    pub id: String,
    /// Human-readable name
    pub name: String,
    /// Lua 5.4 source defining a global `on_slot(ctx)` function.
    pub source: String,
    /// Seed of the script's `ctx.random()`, 0 without one. The same seed, source and chain give
    /// the same run.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint", optional))]
    pub seed: Option<u64>,
    /// The most Lua VM instructions one `on_slot` call may run before it is stopped.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint", optional))]
    pub instruction_limit: Option<u64>,
    /// The first slot the script is called at, counted from the scenario's base slot as an
    /// override's `scenarioRelativeSlot` is. Without it, the slot after the base slot.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint", optional))]
    pub active_from: Option<Slot>,
    /// The slot the script stops at, counted the same way: it is called at slots before this
    /// one, then removed. Without it, the script runs until it is unregistered.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint", optional))]
    pub active_until: Option<Slot>,
    /// Call the script every this many slots, starting at its first active slot. Without it,
    /// every slot.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | bigint", optional))]
    pub every: Option<Slot>,
}

/// Configuration for scenario execution
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioConfig {
    /// Whether scenarios are enabled
    pub enabled: bool,
    /// Currently active scenario
    pub active_scenario: Option<String>,
    /// Whether to auto-save scenario changes
    pub auto_save: bool,
}

impl Default for ScenarioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            active_scenario: None,
            auto_save: true,
        }
    }
}

// ========================================
// YAML Template File Types
// ========================================

/// YAML representation of an override template loaded from file
/// References an external IDL file via idl_file_path
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlOverrideTemplateFile {
    pub id: String,
    pub name: String,
    pub description: String,
    pub protocol: String,
    pub version: String,
    pub account_type: String,
    #[serde(default)]
    pub properties: Vec<YamlProperty>,
    #[serde(default)]
    pub constants: HashMap<String, YamlConstantDefinition>,
    #[serde(default)]
    pub idl_file_path: Option<String>,
    pub address: YamlAccountAddress,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional context/instructions specifically for LLMs using this template
    #[serde(default)]
    pub llm_context: Option<String>,
}

impl YamlOverrideTemplateFile {
    /// Convert file-based template to runtime OverrideTemplate with loaded IDL
    pub fn to_override_template(self, idl: Idl) -> Result<OverrideTemplate, String> {
        Ok(OverrideTemplate {
            id: self.id,
            name: self.name,
            description: self.description,
            protocol: self.protocol,
            idl: Some(idl),
            address: self.address.into(),
            account_type: self.account_type,
            properties: self
                .properties
                .into_iter()
                .map(Property::try_from)
                .collect::<Result<_, _>>()?,
            constants: self
                .constants
                .into_iter()
                .map(|(k, v)| (k, v.into()))
                .collect(),
            tags: self.tags,
            llm_context: self.llm_context,
            raw_layout: false,
            raw_layout_guard: None,
            keep_alive: Vec::new(),
        })
    }
}

/// YAML representation of a constant option
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlConstantOption {
    /// Unique identifier for this option
    pub id: String,
    /// Human-readable label
    pub label: String,
    /// Description of when to use this option
    #[serde(default)]
    pub description: Option<String>,
    /// The actual value (typically a pubkey)
    pub value: String,
    /// Additional metadata
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

impl From<YamlConstantOption> for ConstantOption {
    fn from(yaml: YamlConstantOption) -> Self {
        ConstantOption {
            id: yaml.id,
            label: yaml.label,
            description: yaml.description,
            value: yaml.value,
            metadata: yaml.metadata,
        }
    }
}

/// Source for constant options - either inline or from verified tokens registry
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum YamlConstantSource {
    /// Inline options defined in the YAML
    Inline { options: Vec<YamlConstantOption> },
    /// Reference to the verified tokens registry
    TokensRef {
        /// Type of reference - currently only "verified_tokens" is supported
        source: String,
        /// Optional filter for which tokens to include (e.g., by tags like "major", "stable")
        #[serde(default)]
        filter_tags: Vec<String>,
        /// Optional limit on number of tokens to include
        #[serde(default)]
        limit: Option<usize>,
        /// Optional required suffix on the token's mint address (e.g. "pump")
        #[serde(default)]
        address_suffix: Option<String>,
    },
}

/// YAML representation of a constant definition
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlConstantDefinition {
    /// Human-readable label for this constant type
    pub label: String,
    /// Description of what this constant represents
    #[serde(default)]
    pub description: Option<String>,
    /// The source of options - either inline or from a reference
    #[serde(flatten)]
    pub source: YamlConstantSource,
}

impl YamlConstantDefinition {
    /// Convert to runtime ConstantDefinition, resolving verified tokens references
    pub fn to_constant_definition(self) -> ConstantDefinition {
        let options = match self.source {
            YamlConstantSource::Inline { options } => options.into_iter().map(Into::into).collect(),
            YamlConstantSource::TokensRef {
                source,
                filter_tags,
                limit,
                address_suffix,
            } => {
                if source == "verified_tokens" {
                    use crate::verified_tokens::VERIFIED_TOKENS;

                    let mut tokens: Vec<_> = VERIFIED_TOKENS
                        .iter()
                        .filter(|_token| {
                            // If no filter tags specified, include all tokens
                            if filter_tags.is_empty() {
                                return true;
                            }
                            // Check if token has any of the filter tags
                            // The tags are stored in the CSV but not parsed into TokenInfo yet
                            // For now, we'll include all tokens when filter is specified
                            // TODO: Parse tags from CSV into TokenInfo struct
                            true
                        })
                        .filter(|token| {
                            address_suffix
                                .as_deref()
                                .map_or(true, |suffix| token.address.ends_with(suffix))
                        })
                        .map(|token| ConstantOption {
                            // The mint address: unique even when symbols collide
                            id: token.address.clone(),
                            label: format!("{} ({})", token.symbol, token.name),
                            description: Some(token.name.clone()),
                            value: token.address.clone(),
                            metadata: {
                                let mut meta = HashMap::new();
                                meta.insert(
                                    "symbol".to_string(),
                                    serde_json::Value::String(token.symbol.clone()),
                                );
                                meta.insert(
                                    "decimals".to_string(),
                                    serde_json::Value::Number(token.decimals.into()),
                                );
                                if let Some(ref logo) = token.logo_uri {
                                    meta.insert(
                                        "logo_uri".to_string(),
                                        serde_json::Value::String(logo.clone()),
                                    );
                                }
                                meta
                            },
                        })
                        .collect();

                    // Deterministic order keeps search_constant_options paging stable
                    tokens.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));

                    // Apply limit if specified
                    if let Some(limit) = limit {
                        tokens.truncate(limit);
                    }

                    tokens
                } else {
                    // Unknown source type - return empty options
                    Vec::new()
                }
            }
        };

        ConstantDefinition {
            label: self.label,
            description: self.description,
            options,
        }
    }
}

// Keep From impl for backward compatibility but use the new method
impl From<YamlConstantDefinition> for ConstantDefinition {
    fn from(yaml: YamlConstantDefinition) -> Self {
        yaml.to_constant_definition()
    }
}

/// YAML representation of a property (supports both simple string and full object format)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum YamlProperty {
    /// Simple string format: just the path (e.g., "liquidity", "fees.swap_fee_numerator")
    Simple(String),
    /// Full object format with all metadata
    Full {
        /// The path to the field in the IDL
        path: String,
        /// The serialized [`PropertyKind`]; defaults to a field
        #[serde(default, rename = "type")]
        kind: Option<String>,
        /// Human-readable label for the UI (optional)
        #[serde(default)]
        label: Option<String>,
        /// Description of the field (optional)
        #[serde(default)]
        description: Option<String>,
        /// For constant_ref type: the name of the constant definition to use
        #[serde(default)]
        constant: Option<String>,
        /// Raw-layout only: byte offset of this field within the account
        #[serde(default)]
        offset: Option<usize>,
        /// Raw-layout only: how this field's bytes are produced
        #[serde(default)]
        encoding: Option<RawEncoding>,
        /// For dynamic_ref type: the MCP tool whose result supplies the options
        #[serde(default)]
        source: Option<String>,
        /// For input type: the value's IDL type
        #[serde(default)]
        value_type: Option<anchor_lang_idl::types::IdlType>,
    },
}

impl TryFrom<YamlProperty> for Property {
    type Error = String;

    fn try_from(yaml: YamlProperty) -> Result<Self, Self::Error> {
        match yaml {
            YamlProperty::Simple(path) => Ok(Property::field(path)),
            YamlProperty::Full {
                path,
                kind,
                label,
                description,
                constant,
                offset,
                encoding,
                source,
                value_type,
            } => {
                let kind = PropertyKind::from_yaml(kind.as_deref(), source, value_type)
                    .map_err(|e| format!("property '{path}': {e}"))?;
                Ok(Property {
                    path,
                    kind,
                    label,
                    description,
                    constant,
                    offset,
                    encoding,
                })
            }
        }
    }
}

/// YAML representation of a typed property (deprecated, for backward compatibility)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum YamlPropertyType {
    /// A regular field from the IDL
    Field { name: String },
    /// A reference to a constant definition
    ConstantRef { name: String, constant: String },
}

impl From<YamlPropertyType> for Property {
    fn from(yaml: YamlPropertyType) -> Self {
        match yaml {
            YamlPropertyType::Field { name } => Property::field(name),
            YamlPropertyType::ConstantRef { name, constant } => {
                Property::constant_ref(name, constant)
            }
        }
    }
}

#[allow(deprecated)]
impl From<YamlPropertyType> for PropertyType {
    fn from(yaml: YamlPropertyType) -> Self {
        match yaml {
            YamlPropertyType::Field { name } => PropertyType::Field { name },
            YamlPropertyType::ConstantRef { name, constant } => {
                PropertyType::ConstantRef { name, constant }
            }
        }
    }
}

/// Collection of override templates sharing the same IDL
/// Used when one YAML file defines multiple templates (e.g., multiple Pyth price feeds)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlOverrideTemplateCollection {
    /// Protocol these templates are for
    pub protocol: String,
    /// Version identifier
    pub version: String,
    /// Account type name from the IDL (optional, can be overridden per template)
    #[serde(default)]
    pub account_type: Option<String>,
    /// Path to shared IDL file. Absent for programs that publish no IDL.
    #[serde(default)]
    pub idl_file_path: Option<String>,
    /// Common tags for all templates
    #[serde(default)]
    pub tags: Vec<String>,
    /// Protocol-specific constants shared by all templates in this collection
    #[serde(default)]
    pub constants: HashMap<String, YamlConstantDefinition>,
    /// LLM context shared by all templates in this collection, placed before each template's own
    #[serde(default)]
    pub llm_context: Option<String>,
    /// Selects offset-and-encoding writes for programs with no usable IDL.
    #[serde(default)]
    pub raw_layout: bool,
    /// Optional fixed-layout identity checked before and after raw byte writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_layout_guard: Option<RawLayoutGuard>,
    /// Keep-alive imports every template in this file inherits. A template's own `keep_alive`
    /// list replaces it.
    #[serde(default)]
    pub keep_alive: Vec<YamlKeepAliveImport>,
    /// The templates
    pub templates: Vec<YamlOverrideTemplateEntry>,
}

/// Individual template entry in a collection
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlOverrideTemplateEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Account type name from the IDL (overrides collection-level account_type)
    #[serde(default)]
    pub idl_account_name: Option<String>,
    /// Properties with full metadata
    #[serde(default)]
    pub properties: Vec<YamlProperty>,
    pub address: YamlAccountAddress,
    /// Optional context/instructions specifically for LLMs using this template
    #[serde(default)]
    pub llm_context: Option<String>,
    /// Replaces the keep-alive list the template inherits from its file; `[]` turns it off.
    #[serde(default)]
    pub keep_alive: Option<Vec<YamlKeepAliveImport>>,
}

// ========================================
// Raw byte layouts (programs with no usable IDL)
// ========================================

/// How a raw-layout field's bytes are produced. Every variant is integer-exact: values arrive as
/// JSON integers or decimal strings and are written little-endian, never routed through f64.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum RawEncoding {
    U8,
    U16,
    U32,
    U64,
    U128,
    I32,
    I64,
    I128,
    /// A signed 32-bit value written to `count` slots, `stride` bytes apart.
    ///
    /// Exists because some layouts repeat one logical setting across a run of fixed-size records, and
    /// exposing one property per record means exposing several that must agree - a worse footgun than
    /// whatever it was meant to fix, such as a quote ladder repeated across fixed-size records.
    I32Strided {
        count: usize,
        stride: usize,
    },
    /// An unsigned 64-bit value written to `count` slots, `stride` bytes apart.
    U64Strided {
        count: usize,
        stride: usize,
    },
    /// A logical unsigned 64-bit value XORed with `mask` before being written.
    U64Xor {
        mask: u64,
    },
    /// A logical signed 64-bit value XORed with `mask` before being written.
    I64Xor {
        mask: u64,
    },
    /// A base58 pubkey, written as 32 bytes.
    Bytes32,
    /// The slot the override materializes at, plus the supplied signed offset. `lead` is used only
    /// when the caller explicitly supplies JSON `null`; omitting the property performs no write.
    /// A negative offset before slot zero saturates at zero, while positive overflow is rejected.
    Slot {
        lead: i64,
    },
    /// A relative slot XORed with `mask` before being written.
    SlotXor {
        lead: i64,
        mask: u64,
    },
}

impl RawEncoding {
    /// Byte width of this encoding.
    pub fn width(&self) -> usize {
        match self {
            RawEncoding::U8 => 1,
            RawEncoding::U16 => 2,
            RawEncoding::U32 | RawEncoding::I32 | RawEncoding::I32Strided { .. } => 4,
            RawEncoding::U64
            | RawEncoding::U64Strided { .. }
            | RawEncoding::U64Xor { .. }
            | RawEncoding::I64
            | RawEncoding::I64Xor { .. }
            | RawEncoding::Slot { .. }
            | RawEncoding::SlotXor { .. } => 8,
            RawEncoding::U128 | RawEncoding::I128 => 16,
            RawEncoding::Bytes32 => 32,
        }
    }

    /// How many times the encoded value is written, and the byte step between writes.
    ///
    /// Every scalar writes once. Returning this uniformly lets `materialize` place strided and scalar
    /// encodings with the same loop instead of special-casing one of them.
    pub fn placements(&self) -> (usize, usize) {
        match self {
            RawEncoding::I32Strided { count, stride }
            | RawEncoding::U64Strided { count, stride } => (*count, *stride),
            other => (1, other.width()),
        }
    }

    /// The little-endian bytes for `value`. `target_slot` is only read by [`RawEncoding::Slot`].
    pub fn encode(&self, value: &serde_json::Value, target_slot: Slot) -> Result<Vec<u8>, String> {
        // Read the digits as text so nothing passes through f64, which cannot hold a u128
        // exactly. A decimal string is the only way to express values above u64::MAX in JSON.
        let digits = |what: &str| -> Result<String, String> {
            match value {
                serde_json::Value::Number(n) if n.as_u64().is_none() && n.as_i64().is_none() => {
                    Err(format!(
                        "{n} exceeds what a JSON number can hold exactly; pass this {what} as a \
                         decimal string instead"
                    ))
                }
                serde_json::Value::Number(n) => Ok(n.to_string()),
                serde_json::Value::String(s) => Ok(s.trim().to_string()),
                other => Err(format!(
                    "expected a number or decimal string for {what}, found {other}"
                )),
            }
        };
        macro_rules! int {
            ($ty:ty, $what:expr) => {{
                let d = digits($what)?;
                d.parse::<$ty>()
                    .map_err(|e| format!("invalid {}: '{d}': {e}", $what))?
                    .to_le_bytes()
                    .to_vec()
            }};
        }
        Ok(match self {
            RawEncoding::U8 => int!(u8, "u8"),
            RawEncoding::U16 => int!(u16, "u16"),
            RawEncoding::U32 => int!(u32, "u32"),
            RawEncoding::U64 | RawEncoding::U64Strided { .. } => int!(u64, "u64"),
            RawEncoding::U64Xor { mask } => {
                let d = digits("u64")?;
                (d.parse::<u64>()
                    .map_err(|e| format!("invalid u64: '{d}': {e}"))?
                    ^ mask)
                    .to_le_bytes()
                    .to_vec()
            }
            RawEncoding::U128 => int!(u128, "u128"),
            RawEncoding::I32 | RawEncoding::I32Strided { .. } => int!(i32, "i32"),
            RawEncoding::I64 => int!(i64, "i64"),
            RawEncoding::I64Xor { mask } => {
                let d = digits("i64")?;
                ((d.parse::<i64>()
                    .map_err(|e| format!("invalid i64: '{d}': {e}"))? as u64)
                    ^ mask)
                    .to_le_bytes()
                    .to_vec()
            }
            RawEncoding::I128 => int!(i128, "i128"),
            RawEncoding::Bytes32 => {
                let text = value
                    .as_str()
                    .ok_or_else(|| "expected a base58 pubkey string".to_string())?;
                Pubkey::from_str(text)
                    .map_err(|e| format!("invalid pubkey '{text}': {e}"))?
                    .to_bytes()
                    .to_vec()
            }
            RawEncoding::Slot { lead } => {
                let lead = match value {
                    serde_json::Value::Null => *lead,
                    _ => {
                        let d = digits("slot lead")?;
                        d.parse::<i64>()
                            .map_err(|e| format!("invalid slot lead: '{d}': {e}"))?
                    }
                };
                let slot = slot_with_lead(target_slot, lead)?;
                slot.to_le_bytes().to_vec()
            }
            RawEncoding::SlotXor { lead, mask } => {
                let lead = match value {
                    serde_json::Value::Null => *lead,
                    _ => {
                        let d = digits("slot lead")?;
                        d.parse::<i64>()
                            .map_err(|e| format!("invalid slot lead: '{d}': {e}"))?
                    }
                };
                (slot_with_lead(target_slot, lead)? ^ mask)
                    .to_le_bytes()
                    .to_vec()
            }
        })
    }
}

fn slot_with_lead(target_slot: Slot, lead: i64) -> Result<Slot, String> {
    if lead >= 0 {
        target_slot
            .checked_add(lead as u64)
            .ok_or_else(|| format!("slot {target_slot} plus lead {lead} exceeds u64::MAX"))
    } else {
        Ok(target_slot.saturating_sub(lead.unsigned_abs()))
    }
}

impl OverrideTemplate {
    /// Validates every byte placement before a template enters the registry.
    pub fn validate_raw_layout(&self) -> Result<(), String> {
        if !self.raw_layout {
            return Err(format!("template '{}' is not a raw layout", self.id));
        }

        if let Some(guard) = &self.raw_layout_guard {
            guard.validate()?;
        }
        let mut paths = HashSet::new();
        let mut occupied = Vec::<(usize, usize, &str)>::new();
        for property in &self.properties {
            if property.path.trim().is_empty() {
                return Err("raw-layout property path must not be empty".to_string());
            }
            if !paths.insert(property.path.as_str()) {
                return Err(format!(
                    "raw-layout property path '{}' is defined more than once",
                    property.path
                ));
            }

            // Constant references select PDA seeds or catalog values; they are not account writes.
            if property.is_constant_ref() {
                if property.offset.is_some() || property.encoding.is_some() {
                    return Err(format!(
                        "raw-layout selector '{}' must not define an offset or encoding",
                        property.path
                    ));
                }
                let constant = property.constant.as_deref().ok_or_else(|| {
                    format!(
                        "raw-layout selector '{}' is missing a constant name",
                        property.path
                    )
                })?;
                if !self.constants.contains_key(constant) {
                    return Err(format!(
                        "raw-layout selector '{}' references unknown constant '{}'",
                        property.path, constant
                    ));
                }
                continue;
            }
            // Inputs are given to the override, never written to the account.
            if matches!(property.kind, PropertyKind::Input { .. }) {
                if property.offset.is_some() || property.encoding.is_some() {
                    return Err(format!(
                        "raw-layout input '{}' must not define an offset or encoding",
                        property.path
                    ));
                }
                continue;
            }
            if property.constant.is_some() {
                return Err(format!(
                    "writable raw-layout property '{}' must not define a selector constant",
                    property.path
                ));
            }

            let offset = property.offset.ok_or_else(|| {
                format!(
                    "writable raw-layout property '{}' is missing an offset",
                    property.path
                )
            })?;
            let encoding = property.encoding.as_ref().ok_or_else(|| {
                format!(
                    "writable raw-layout property '{}' is missing an encoding",
                    property.path
                )
            })?;
            let (count, stride) = encoding.placements();
            if count == 0 {
                return Err(format!(
                    "writable raw-layout property '{}' has zero placements",
                    property.path
                ));
            }
            if count > 1 && stride < encoding.width() {
                return Err(format!(
                    "writable raw-layout property '{}' has stride {}, smaller than its {} byte width",
                    property.path,
                    stride,
                    encoding.width()
                ));
            }

            for index in 0..count {
                let start = offset
                    .checked_add(
                        index
                            .checked_mul(stride)
                            .ok_or_else(|| format!("stride overflow for '{}'", property.path))?,
                    )
                    .ok_or_else(|| format!("offset overflow for '{}'", property.path))?;
                let end = start
                    .checked_add(encoding.width())
                    .ok_or_else(|| format!("offset overflow for '{}'", property.path))?;

                occupied.push((start, end, property.path.as_str()));
            }
        }

        // Sorting once avoids comparing every placement with every earlier placement. After the
        // sort, any overlap must involve two neighboring ranges because each range is half-open.
        occupied.sort_unstable_by_key(|(start, _, _)| *start);
        for ranges in occupied.windows(2) {
            let (start, end, path) = ranges[0];
            let (other_start, other_end, other_path) = ranges[1];
            if other_start < end {
                return Err(format!(
                    "raw-layout properties '{path}' at bytes {start}..{end} and '{other_path}' at \
                     bytes {other_start}..{other_end} overlap"
                ));
            }
        }

        Ok(())
    }

    /// Writes `values` into a copy of `data` using each property's offset and encoding.
    pub fn materialize_raw_layout(
        &self,
        data: &[u8],
        values: &HashMap<String, serde_json::Value>,
        target_slot: Slot,
    ) -> Result<Vec<u8>, String> {
        self.validate_raw_layout()?;
        if let Some(guard) = &self.raw_layout_guard {
            guard.check(data)?;
        }
        let mut out = data.to_vec();
        for (name, value) in values {
            let property = self
                .properties
                .iter()
                .find(|p| &p.path == name)
                .ok_or_else(|| format!("'{name}' is not a property of this raw-layout template"))?;
            let (Some(offset), Some(encoding)) = (property.offset, property.encoding.as_ref())
            else {
                return Err(format!("property '{name}' has no offset or encoding"));
            };
            let bytes = encoding.encode(value, target_slot)?;
            let (count, stride) = encoding.placements();
            for i in 0..count {
                let at = offset
                    .checked_add(
                        i.checked_mul(stride)
                            .ok_or_else(|| format!("stride overflow for '{name}'"))?,
                    )
                    .ok_or_else(|| format!("offset overflow for '{name}'"))?;
                let end = at
                    .checked_add(bytes.len())
                    .ok_or_else(|| format!("offset overflow for '{name}'"))?;
                if end > out.len() {
                    // Scalars keep the original wording; only a strided run needs to explain itself.
                    return Err(if count == 1 {
                        format!(
                            "'{name}' at offset {offset} + {} bytes exceeds the {} byte account",
                            bytes.len(),
                            out.len()
                        )
                    } else {
                        format!(
                            "'{name}' writes {count} x {} bytes from offset {offset} every \
                             {stride}, which exceeds the {} byte account",
                            bytes.len(),
                            out.len()
                        )
                    });
                }
                out[at..end].copy_from_slice(&bytes);
            }
        }
        if let Some(guard) = &self.raw_layout_guard {
            guard.check(&out)?;
            let offset = guard.version_offset as usize;
            if data[offset..offset + 8] != out[offset..offset + 8] {
                return Err("raw-layout write changed the guarded schema version".into());
            }
        }
        Ok(out)
    }
}

/// Walks a dot-notation path: struct fields by name, array elements by index.
///
/// Returns the last named field and the type at the path's end. They differ on a trailing index:
/// `price_info_accounts.0` is documented by the array but its value is one Pubkey.
fn resolve_idl_path<'a>(
    idl: &'a Idl,
    account_type: &str,
    path: &str,
) -> Result<
    (
        &'a anchor_lang_idl::types::IdlField,
        &'a anchor_lang_idl::types::IdlType,
    ),
    String,
> {
    use anchor_lang_idl::types::{IdlDefinedFields, IdlType, IdlTypeDefTy};

    fn named_fields<'a>(
        idl: &'a Idl,
        type_name: &str,
    ) -> Result<&'a Vec<anchor_lang_idl::types::IdlField>, String> {
        let def = idl
            .types
            .iter()
            .find(|t| t.name == type_name)
            .ok_or_else(|| format!("type '{}' not found in IDL types", type_name))?;
        match &def.ty {
            IdlTypeDefTy::Struct {
                fields: Some(IdlDefinedFields::Named(fields)),
            } => Ok(fields),
            _ => Err(format!("'{}' is not a struct with named fields", type_name)),
        }
    }

    let mut segments = path.split('.');
    let first = segments
        .next()
        .ok_or_else(|| format!("empty property path for '{}'", account_type))?;
    let mut field = named_fields(idl, account_type)?
        .iter()
        .find(|f| f.name == first)
        .ok_or_else(|| format!("field '{}' not found in '{}'", first, account_type))?;
    let mut ty: &IdlType = &field.ty;

    for segment in segments {
        match ty {
            // An index descends into the element type while `field` stays on the array,
            // which is what documents it.
            IdlType::Array(inner, _) | IdlType::Vec(inner) => {
                segment.parse::<usize>().map_err(|_| {
                    format!("'{}' is an array; '{}' is not an index", path, segment)
                })?;
                ty = inner.as_ref();
            }
            IdlType::Defined { name, .. } => {
                field = named_fields(idl, name)?
                    .iter()
                    .find(|f| f.name == segment)
                    .ok_or_else(|| format!("field '{}' not found in type '{}'", segment, name))?;
                ty = &field.ty;
            }
            other => {
                return Err(format!(
                    "cannot descend into '{}': leaf type {:?} has no fields",
                    segment, other
                ));
            }
        }
    }

    Ok((field, ty))
}

/// The IDL type of the value a property path writes. For a path ending on an index this is the
/// array's element type, not the array - the conversion needs the element to encode it.
pub fn resolve_idl_type<'a>(
    idl: &'a Idl,
    account_type: &str,
    path: &str,
) -> Result<&'a anchor_lang_idl::types::IdlType, String> {
    resolve_idl_path(idl, account_type, path).map(|(_, ty)| ty)
}

fn idl_field_docs(idl: &Idl, account_type: &str, path: &str) -> Option<String> {
    // The containing field, deliberately: an array element carries no docs of its own.
    let docs = &resolve_idl_path(idl, account_type, path).ok()?.0.docs;
    if docs.is_empty() {
        return None;
    }
    Some(docs.join(" "))
}

/// Fills in each property's `description` from the IDL's own `docs` when the template did not
/// supply one, so field guidance is not written twice.
fn describe_properties_from_idl(
    properties: Vec<YamlProperty>,
    idl: Option<&Idl>,
    account_type: &str,
) -> Result<Vec<Property>, String> {
    properties
        .into_iter()
        .map(|yaml| {
            let mut property = Property::try_from(yaml)?;
            if property.description.is_none() {
                // Only a fallback. A raw_layout collection with no IDL must spell out every
                // description in the YAML, since there is no schema to borrow docs from.
                property.description =
                    idl.and_then(|idl| idl_field_docs(idl, account_type, &property.path));
            }
            Ok(property)
        })
        .collect()
}

impl YamlOverrideTemplateCollection {
    /// Convert collection to runtime OverrideTemplates with loaded IDL
    pub fn to_override_templates(self, idl: Option<Idl>) -> Result<Vec<OverrideTemplate>, String> {
        if self.raw_layout_guard.is_some() && !self.raw_layout {
            return Err("raw-layout guard requires raw_layout: true".into());
        }
        // Convert constants once for sharing
        let constants: HashMap<String, ConstantDefinition> = self
            .constants
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect();

        let default_account_type = self.account_type.clone().unwrap_or_default();

        self.templates
            .into_iter()
            .map(|entry| {
                let account_type = entry
                    .idl_account_name
                    .unwrap_or_else(|| default_account_type.clone());
                let llm_context = match (&self.llm_context, entry.llm_context) {
                    (Some(shared), Some(own)) => Some(format!("{}\n\n{own}", shared.trim_end())),
                    (shared, own) => own.or_else(|| shared.clone()),
                };
                let properties =
                    describe_properties_from_idl(entry.properties, idl.as_ref(), &account_type)
                        .map_err(|e| format!("template '{}': {e}", entry.id))?;
                Ok(OverrideTemplate {
                    id: entry.id,
                    name: entry.name,
                    description: entry.description,
                    protocol: self.protocol.clone(),
                    idl: idl.clone(),
                    address: entry.address.into(),
                    properties,
                    account_type,
                    constants: constants.clone(),
                    tags: self.tags.clone(),
                    llm_context,
                    raw_layout: self.raw_layout,
                    raw_layout_guard: self.raw_layout_guard.clone(),
                    keep_alive: entry
                        .keep_alive
                        .unwrap_or_else(|| self.keep_alive.clone())
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                })
            })
            .collect()
    }
}

// ========================================
// Keep-alive
// ========================================

/// A keep-alive import as YAML writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlKeepAliveImport {
    pub template: String,
    pub address: YamlKeepAliveAddress,
    pub values: HashMap<String, serde_json::Value>,
}

/// Where a keep-alive import writes, as YAML writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum YamlKeepAliveAddress {
    /// The account the importing override writes.
    Override,
    /// The pubkey the importing override is given in its `input` property `value`.
    Input {
        value: String,
    },
    Pubkey {
        value: String,
    },
    Pda {
        program_id: String,
        seeds: Vec<YamlPdaSeed>,
    },
}

impl From<YamlKeepAliveImport> for KeepAliveImport {
    fn from(yaml: YamlKeepAliveImport) -> Self {
        let address = match yaml.address {
            YamlKeepAliveAddress::Override => KeepAliveAddress::Override,
            YamlKeepAliveAddress::Input { value } => KeepAliveAddress::Input(value),
            YamlKeepAliveAddress::Pubkey { value } => {
                KeepAliveAddress::Account(AccountAddress::Pubkey(value))
            }
            YamlKeepAliveAddress::Pda { program_id, seeds } => {
                KeepAliveAddress::Account(AccountAddress::Pda {
                    program_id,
                    seeds: seeds.into_iter().map(Into::into).collect(),
                })
            }
        };
        KeepAliveImport {
            template: yaml.template,
            address,
            values: yaml.values,
        }
    }
}

/// A keep-alive template a template imports. Keep-alive covers what a protocol's own off-chain
/// actor writes every slot, such as a market maker republishing its quote: from the slot an override
/// of the importing template plays until the network is reset, the surfnet applies `template` with
/// `values` to `address` every slot, as an ordinary override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeepAliveImport {
    /// The keep-alive template applied.
    pub template: String,
    pub address: KeepAliveAddress,
    /// The template's values. Strings starting with `$` are filled in every slot; see
    /// [`resolve_keep_alive_value`].
    pub values: HashMap<String, serde_json::Value>,
}

/// Where a keep-alive import writes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepAliveAddress {
    /// The account the importing override writes.
    Override,
    /// The pubkey the importing override is given in this `input` property, which is never
    /// written: the client that picks the account supplies it, such as a market's oracle.
    Input(String),
    /// A fixed or derived address. PDA seeds resolve against the importing override's values.
    Account(AccountAddress),
}

impl KeepAliveImport {
    /// The address to write, given the address the importing override wrote and its values.
    pub fn address(
        &self,
        written: Pubkey,
        values: &HashMap<String, serde_json::Value>,
    ) -> Option<Pubkey> {
        match &self.address {
            KeepAliveAddress::Override => Some(written),
            KeepAliveAddress::Input(name) => values
                .get(name)?
                .as_str()
                .and_then(|address| Pubkey::from_str(address).ok()),
            KeepAliveAddress::Account(address) => address.resolve(Some(values)),
        }
    }

    /// The values with their placeholders filled in for `clock`.
    pub fn values_at(
        &self,
        clock: &KeepAliveClock,
    ) -> Result<HashMap<String, serde_json::Value>, String> {
        self.values
            .iter()
            .map(|(path, value)| {
                resolve_keep_alive_value(value, clock)
                    .map(|value| (path.clone(), value))
                    .map_err(|e| format!("'{path}': {e}"))
            })
            .collect()
    }

    /// Checks what can be checked without the templates: the values and a fixed address.
    pub fn validate(&self) -> Result<(), String> {
        let template = &self.template;
        if self.values.is_empty() {
            return Err(format!("keep-alive '{template}' writes nothing"));
        }
        let program_or_address = match &self.address {
            KeepAliveAddress::Account(AccountAddress::Pubkey(address)) => Some(address),
            KeepAliveAddress::Account(AccountAddress::Pda { program_id, .. }) => Some(program_id),
            _ => None,
        };
        if let Some(address) = program_or_address {
            Pubkey::from_str(address).map_err(|e| {
                format!("keep-alive '{template}': invalid address '{address}': {e}")
            })?;
        }
        let clock = KeepAliveClock {
            slot: 0,
            unix_time_ms: 0,
        };
        self.values_at(&clock)
            .map_err(|e| format!("keep-alive '{template}': {e}"))?;
        Ok(())
    }
}

impl OverrideTemplate {
    /// The input properties keep-alive imports read addresses from. They are never written.
    pub fn keep_alive_inputs(&self) -> impl Iterator<Item = &str> {
        self.keep_alive
            .iter()
            .filter_map(|import| match &import.address {
                KeepAliveAddress::Input(name) => Some(name.as_str()),
                _ => None,
            })
    }

    /// The seeds keep-alive PDAs are derived from that are not fields of this template. Like the
    /// override's own PDA seeds, they only name an account and are never written.
    pub fn keep_alive_pda_seeds(&self) -> Vec<String> {
        self.keep_alive
            .iter()
            .filter_map(|import| match &import.address {
                KeepAliveAddress::Account(address) => Some(address.get_pda_seed_references()),
                _ => None,
            })
            .flatten()
            .filter(|seed| {
                !self
                    .properties
                    .iter()
                    .any(|p| &p.path == seed && p.is_field())
            })
            .collect()
    }
}

/// The slot and block time keep-alive values are filled in for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepAliveClock {
    pub slot: Slot,
    /// Unix time in milliseconds the slot's Clock sysvar is set from; its `unix_timestamp` is this
    /// in seconds.
    pub unix_time_ms: u64,
}

/// A keep-alive value with its placeholder filled in for `clock`: `$slot`, `$slot+N`, `$slot-N`,
/// `$unix_s`, `$unix_ms`, `$unix_us` and `$unix_ns` become integers. Any other value is returned
/// as given.
pub fn resolve_keep_alive_value(
    value: &serde_json::Value,
    clock: &KeepAliveClock,
) -> Result<serde_json::Value, String> {
    let Some(text) = value
        .as_str()
        .and_then(|text| text.trim().strip_prefix('$'))
    else {
        return Ok(value.clone());
    };
    let ms = clock.unix_time_ms;
    let resolved = match text {
        "unix_s" => Some(ms / 1_000),
        "unix_ms" => Some(ms),
        "unix_us" => ms.checked_mul(1_000),
        "unix_ns" => ms.checked_mul(1_000_000),
        _ => {
            let rest = text
                .strip_prefix("slot")
                .ok_or_else(|| format!("unknown placeholder '${text}'"))?;
            match rest.chars().next() {
                None => Some(clock.slot),
                Some('+') => rest[1..]
                    .parse::<u64>()
                    .ok()
                    .and_then(|lead| clock.slot.checked_add(lead)),
                Some('-') => rest[1..]
                    .parse::<u64>()
                    .ok()
                    .map(|lag| clock.slot.saturating_sub(lag)),
                _ => return Err(format!("unknown placeholder '${text}'")),
            }
        }
    }
    .ok_or_else(|| format!("'${text}' does not fit a u64"))?;
    Ok(serde_json::Value::from(resolved))
}

/// YAML representation of an override template with embedded IDL
/// Used for RPC methods where file access is not available
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YamlOverrideTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub protocol: String,
    pub version: String,
    pub account_type: String,
    pub idl: Idl,
    pub address: YamlAccountAddress,
    #[serde(default)]
    pub properties: Vec<YamlProperty>,
    #[serde(default)]
    pub constants: HashMap<String, YamlConstantDefinition>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional context/instructions specifically for LLMs using this template
    #[serde(default)]
    pub llm_context: Option<String>,
}

impl YamlOverrideTemplate {
    /// Convert to runtime OverrideTemplate
    pub fn to_override_template(self) -> Result<OverrideTemplate, String> {
        Ok(OverrideTemplate {
            id: self.id,
            name: self.name,
            description: self.description,
            protocol: self.protocol,
            idl: Some(self.idl),
            address: self.address.into(),
            account_type: self.account_type,
            properties: self
                .properties
                .into_iter()
                .map(Property::try_from)
                .collect::<Result<_, _>>()?,
            constants: self
                .constants
                .into_iter()
                .map(|(k, v)| (k, v.into()))
                .collect(),
            tags: self.tags,
            llm_context: self.llm_context,
            raw_layout: false,
            raw_layout_guard: None,
            keep_alive: Vec::new(),
        })
    }
}

/// YAML representation of account address
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum YamlAccountAddress {
    Pubkey {
        #[serde(default)]
        value: Option<String>,
    },
    Pda {
        program_id: String,
        seeds: Vec<YamlPdaSeed>,
    },
}

impl From<YamlAccountAddress> for AccountAddress {
    fn from(yaml: YamlAccountAddress) -> Self {
        match yaml {
            YamlAccountAddress::Pubkey { value } => {
                AccountAddress::Pubkey(value.unwrap_or_default())
            }
            YamlAccountAddress::Pda { program_id, seeds } => AccountAddress::Pda {
                program_id,
                seeds: seeds.into_iter().map(|s| s.into()).collect(),
            },
        }
    }
}

/// YAML representation of PDA seeds
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum YamlPdaSeed {
    String {
        value: String,
    },
    Bytes {
        value: Vec<u8>,
    },
    Pubkey {
        value: String,
    },
    PropertyRef {
        value: String,
    },
    /// A u16 value converted to big-endian bytes
    U16Be {
        value: u16,
    },
    /// Reference to a property that should be converted to u16 big-endian bytes
    U16BeRef {
        value: String,
    },
    /// A u16 value converted to little-endian bytes (useful for Pyth shard IDs)
    U16Le {
        value: u16,
    },
    /// Reference to a property that's a 32-byte hex string (e.g., Pyth feed ID)
    Bytes32Ref {
        value: String,
    },
    /// A nested PDA derivation - derives a PDA from inner seeds and uses it as the seed
    DerivedPda {
        program_id: String,
        seeds: Vec<YamlPdaSeed>,
    },
}

impl From<YamlPdaSeed> for PdaSeed {
    fn from(yaml: YamlPdaSeed) -> Self {
        match yaml {
            YamlPdaSeed::String { value } => PdaSeed::String(value),
            YamlPdaSeed::Bytes { value } => PdaSeed::Bytes(value),
            YamlPdaSeed::Pubkey { value } => PdaSeed::Pubkey(value),
            YamlPdaSeed::PropertyRef { value } => PdaSeed::PropertyRef(value),
            YamlPdaSeed::U16Be { value } => PdaSeed::U16Be(value),
            YamlPdaSeed::U16BeRef { value } => PdaSeed::U16BeRef(value),
            YamlPdaSeed::U16Le { value } => PdaSeed::U16Le(value),
            YamlPdaSeed::Bytes32Ref { value } => PdaSeed::Bytes32Ref(value),
            YamlPdaSeed::DerivedPda { program_id, seeds } => PdaSeed::DerivedPda {
                program_id,
                seeds: seeds.into_iter().map(|s| s.into()).collect(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::{
        AccountAddress, OverrideTemplate, PdaSeed, Property, RawLayoutGuard,
        YamlOverrideTemplateCollection,
    };

    #[test]
    fn raw_layout_guard_rejects_invalid_metadata_and_account_identity() {
        let guard = RawLayoutGuard {
            size: 24,
            tag_offset: 0,
            tag: vec![1, 2],
            version_offset: 16,
            versions: vec![8, 9],
        };
        let mut data = vec![0; 24];
        data[..2].copy_from_slice(&guard.tag);
        for version in [8_u64, 9] {
            data[16..24].copy_from_slice(&version.to_le_bytes());
            assert!(guard.check(&data).is_ok());
        }
        for version in [0_u64, 7, 10, u64::MAX] {
            data[16..24].copy_from_slice(&version.to_le_bytes());
            assert!(guard.check(&data).is_err());
        }
        data[16..24].copy_from_slice(&9_u64.to_le_bytes());
        for length in 0..24 {
            assert!(guard.check(&data[..length]).is_err());
        }
        data.push(0);
        assert!(guard.check(&data).is_err());
        data.pop();
        data[0] ^= 1;
        assert!(guard.check(&data).is_err());
        for bad in [
            RawLayoutGuard {
                size: 0,
                ..guard.clone()
            },
            RawLayoutGuard {
                size: 128 * 1024 + 1,
                ..guard.clone()
            },
            RawLayoutGuard {
                tag: vec![],
                ..guard.clone()
            },
            RawLayoutGuard {
                tag: vec![1; 33],
                ..guard.clone()
            },
            RawLayoutGuard {
                versions: vec![],
                ..guard.clone()
            },
            RawLayoutGuard {
                versions: vec![8; 17],
                ..guard.clone()
            },
            RawLayoutGuard {
                versions: vec![8, 8],
                ..guard.clone()
            },
            RawLayoutGuard {
                tag_offset: u32::MAX,
                ..guard.clone()
            },
            RawLayoutGuard {
                version_offset: u32::MAX,
                ..guard.clone()
            },
        ] {
            assert!(bad.validate().is_err());
            assert!(bad.check(&data).is_err());
        }
    }

    #[test]
    fn raw_layout_guard_refuses_schema_changes_even_between_supported_versions() {
        let yaml = r#"
protocol: Fixture
version: v9
raw_layout: true
raw_layout_guard:
  size: 24
  tag_offset: 0
  tag: [1, 2]
  version_offset: 16
  versions: [8, 9]
templates:
  - id: guarded
    name: Guarded
    description: Synthetic guarded account
    address: { type: pubkey }
    properties:
      - path: version
        offset: 16
        encoding: u64
"#;
        let collection: YamlOverrideTemplateCollection = serde_yaml::from_str(yaml).unwrap();
        let mut wrong_mode = collection.clone();
        wrong_mode.raw_layout = false;
        assert!(wrong_mode.to_override_templates(None).is_err());
        let template = collection.to_override_templates(None).unwrap().remove(0);
        let mut data = vec![0; 24];
        data[..2].copy_from_slice(&[1, 2]);
        data[16..24].copy_from_slice(&8_u64.to_le_bytes());
        assert_eq!(
            template
                .materialize_raw_layout(&data, &HashMap::new(), 0)
                .unwrap(),
            data
        );
        let values = HashMap::from([("version".to_string(), serde_json::json!(9))]);
        assert!(
            template
                .materialize_raw_layout(&data, &values, 0)
                .unwrap_err()
                .contains("changed")
        );
        let decoded: OverrideTemplate =
            serde_json::from_value(serde_json::to_value(&template).unwrap()).unwrap();
        assert_eq!(decoded.raw_layout_guard, template.raw_layout_guard);
        data[16..24].copy_from_slice(&10_u64.to_le_bytes());
        assert!(
            template
                .materialize_raw_layout(&data, &HashMap::new(), 0)
                .is_err()
        );
    }

    fn raw_template(properties: Vec<Property>) -> OverrideTemplate {
        OverrideTemplate {
            id: "example-raw".to_string(),
            name: "Example raw layout".to_string(),
            description: "Test template".to_string(),
            protocol: "Example".to_string(),
            idl: None,
            address: AccountAddress::Pubkey(String::new()),
            account_type: String::new(),
            properties,
            constants: HashMap::new(),
            tags: Vec::new(),
            llm_context: None,
            raw_layout: true,
            raw_layout_guard: None,
            keep_alive: Vec::new(),
        }
    }

    fn keep_alive(yaml: &str) -> super::KeepAliveImport {
        serde_yaml::from_str::<super::YamlKeepAliveImport>(yaml)
            .expect("keep-alive yaml")
            .into()
    }

    #[test]
    fn keep_alive_placeholders_become_the_slot_and_block_time() {
        use super::{KeepAliveClock, resolve_keep_alive_value as resolve};
        let clock = KeepAliveClock {
            slot: 1_000,
            unix_time_ms: 1_800_000_000_123,
        };
        let at = |text: &str| resolve(&json!(text), &clock);
        assert_eq!(at("$slot").unwrap(), json!(1_000));
        assert_eq!(at("$slot+200").unwrap(), json!(1_200));
        assert_eq!(at("$slot-1").unwrap(), json!(999));
        assert_eq!(at("$unix_s").unwrap(), json!(1_800_000_000u64));
        assert_eq!(at("$unix_ms").unwrap(), json!(1_800_000_000_123u64));
        assert_eq!(at("$unix_us").unwrap(), json!(1_800_000_000_123_000u64));
        assert_eq!(at("$unix_ns").unwrap(), json!(1_800_000_000_123_000_000u64));
        assert!(at("$tomorrow").is_err());
        assert!(at("$slot*2").is_err());
        assert_eq!(
            resolve(&json!(7), &clock).unwrap(),
            json!(7),
            "plain values stay"
        );
        assert_eq!(at("plain").unwrap(), json!("plain"));
    }

    #[test]
    fn a_keep_alive_import_writes_the_override_an_input_or_a_given_address() {
        use solana_pubkey::Pubkey;
        let (written, oracle, fixed) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let values = HashMap::from([
            ("oracle".to_string(), json!(oracle.to_string())),
            ("seed".to_string(), json!(fixed.to_string())),
        ]);
        let at = |address: &str| {
            keep_alive(&format!(
                "template: t\naddress: {address}\nvalues: {{ slot: $slot }}\n"
            ))
            .address(written, &values)
        };
        assert_eq!(at("{ type: override }"), Some(written));
        assert_eq!(at("{ type: input, value: oracle }"), Some(oracle));
        assert_eq!(at("{ type: input, value: missing }"), None, "not given");
        assert_eq!(
            at(&format!("{{ type: pubkey, value: \"{fixed}\" }}")),
            Some(fixed)
        );
        let program = Pubkey::new_unique();
        assert_eq!(
            at(&format!(
                "{{ type: pda, program_id: \"{program}\", seeds: [{{ type: property_ref, value: seed }}] }}"
            )),
            Some(Pubkey::find_program_address(&[fixed.as_ref()], &program).0),
            "seeds resolve against the importing override's values"
        );
    }

    #[test]
    fn keep_alive_values_are_filled_in_for_the_clock() {
        let import = keep_alive(
            "template: t\naddress: { type: override }\nvalues: { slot: $slot+200, ms: $unix_ms, fixed: 3 }\n",
        );
        let values = import
            .values_at(&super::KeepAliveClock {
                slot: 10,
                unix_time_ms: 5_000,
            })
            .unwrap();
        assert_eq!(values["slot"], json!(210));
        assert_eq!(values["ms"], json!(5_000));
        assert_eq!(values["fixed"], json!(3));
    }

    #[test]
    fn a_file_level_keep_alive_is_inherited_unless_a_template_sets_its_own() {
        let file: super::YamlOverrideTemplateCollection = serde_yaml::from_str(
            r#"
protocol: Example
version: v1
raw_layout: true
keep_alive:
  - { template: fresh, address: { type: override }, values: { slot: $slot } }
templates:
  - id: inherits
    name: Inherits
    description: Inherits
    address: { type: pubkey }
  - id: replaces
    name: Replaces
    description: Replaces
    keep_alive:
      - { template: tick, address: { type: input, value: oracle }, values: { slot: $slot } }
    address: { type: pubkey }
  - id: opts-out
    name: Opts out
    description: Opts out
    keep_alive: []
    address: { type: pubkey }
"#,
        )
        .expect("override file");
        let templates = file.to_override_templates(None).unwrap();
        let imported = |index: usize| -> Vec<&str> {
            templates[index]
                .keep_alive
                .iter()
                .map(|import| import.template.as_str())
                .collect()
        };
        assert_eq!(imported(0), ["fresh"]);
        assert_eq!(imported(1), ["tick"]);
        assert!(imported(2).is_empty());
        assert_eq!(
            templates[1].keep_alive_inputs().collect::<Vec<_>>(),
            ["oracle"]
        );
    }

    #[test]
    fn invalid_keep_alive_imports_are_refused() {
        let refused = |yaml: &str, expected: &str| {
            let error = keep_alive(yaml).validate().expect_err(yaml);
            assert!(error.contains(expected), "{error}");
        };
        refused(
            "template: t\naddress: { type: override }\nvalues: {}\n",
            "writes nothing",
        );
        refused(
            "template: t\naddress: { type: override }\nvalues: { slot: $later }\n",
            "unknown placeholder",
        );
        refused(
            "template: t\naddress: { type: pubkey, value: nope }\nvalues: { slot: 1 }\n",
            "invalid address",
        );
        refused(
            "template: t\naddress: { type: pda, program_id: nope, seeds: [] }\nvalues: { slot: 1 }\n",
            "invalid address",
        );
    }

    #[test]
    fn a_raw_layout_input_is_never_written() {
        use super::{PropertyKind, RawEncoding};

        let mut input = Property::field("oracle".to_string());
        input.kind = PropertyKind::Input {
            value_type: anchor_lang_idl::types::IdlType::Pubkey,
        };
        let mut price = Property::field("price".to_string());
        price.offset = Some(0);
        price.encoding = Some(RawEncoding::U64);
        raw_template(vec![price, input.clone()])
            .validate_raw_layout()
            .expect("an input needs no offset");

        input.offset = Some(8);
        let error = raw_template(vec![input])
            .validate_raw_layout()
            .expect_err("an input with an offset");
        assert!(error.contains("must not define an offset"), "{error}");
    }

    /// The encoding layer must never route a value through f64: a 2^88-scaled price is a 29-digit
    /// integer and f64 carries about 16 significant digits.
    #[test]
    fn raw_encoding_writes_large_values_exactly() {
        use super::RawEncoding;

        let huge: u128 = 50u128 * (1u128 << 88);
        let bytes = RawEncoding::U128
            .encode(&json!(huge.to_string()), 0)
            .expect("decimal string");
        assert_eq!(u128::from_le_bytes(bytes.try_into().unwrap()), huge);

        // A bare JSON number that big has already lost digits, so it must be refused rather than
        // silently written wrong.
        let err = RawEncoding::U128
            .encode(&json!(1.152921504606847e21), 0)
            .expect_err("an inexact JSON number must be refused");
        assert!(err.contains("decimal string"), "unexpected error: {err}");
    }

    #[test]
    fn raw_encoding_handles_signed_and_slot_fields() {
        use super::RawEncoding;

        let bytes = RawEncoding::I64.encode(&json!(-25599i64 << 32), 0).unwrap();
        assert_eq!(i64::from_le_bytes(bytes.try_into().unwrap()) >> 32, -25599);

        // The supplied value is the lead, so one property covers live and stale.
        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(0), 500)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), 500);

        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(-5), 500)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), 495);

        // The manifest lead is the default, used when no value is given.
        let bytes = RawEncoding::Slot { lead: -1 }
            .encode(&json!(null), 500)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), 499);

        // A lead that would go below zero clamps rather than wrapping.
        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(-10), 3)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), 0);

        // Slot is a u64. Values above i64::MAX must not wrap through a signed cast and become zero.
        let large_slot = i64::MAX as u64 + 1;
        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(0), large_slot)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), large_slot);

        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(-1), u64::MAX)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), u64::MAX - 1);

        let bytes = RawEncoding::Slot { lead: 0 }
            .encode(&json!(0), u64::MAX)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), u64::MAX);

        let err = RawEncoding::Slot { lead: 0 }
            .encode(&json!(1), u64::MAX)
            .expect_err("a positive lead must not wrap past u64::MAX");
        assert!(err.contains("exceeds u64::MAX"), "unexpected error: {err}");
    }

    #[test]
    fn raw_encoding_handles_xored_u64_and_slot_fields() {
        use super::RawEncoding;

        let mask = 0x44dd_2288_77ee_1166;
        let logical = 9_997_556_206u64;
        let bytes = RawEncoding::U64Xor { mask }
            .encode(&json!(logical), 0)
            .expect("XOR-obfuscated u64");
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()),
            logical ^ mask
        );

        let exponent_mask = 0x990f_f033_cc55_aaff;
        let bytes = RawEncoding::I64Xor {
            mask: exponent_mask,
        }
        .encode(&json!(-10), 0)
        .expect("XOR-obfuscated i64");
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()) ^ exponent_mask,
            (-10i64) as u64
        );

        let slot_mask = 0x9966_33cc_00ff_aa55;
        let bytes = RawEncoding::SlotXor {
            lead: 200,
            mask: slot_mask,
        }
        .encode(&json!(null), 443_367_679)
        .expect("XOR-obfuscated relative slot");
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()) ^ slot_mask,
            443_367_879
        );

        let bytes = RawEncoding::SlotXor {
            lead: 0,
            mask: slot_mask,
        }
        .encode(&json!(-500), 10)
        .expect("negative lead clamps before XOR");
        assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()) ^ slot_mask, 0);

        let large_slot = i64::MAX as u64 + 42;
        let bytes = RawEncoding::SlotXor {
            lead: 0,
            mask: slot_mask,
        }
        .encode(&json!(0), large_slot)
        .expect("large u64 slot must not truncate");
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()) ^ slot_mask,
            large_slot
        );

        let err = RawEncoding::SlotXor {
            lead: 0,
            mask: slot_mask,
        }
        .encode(&json!(1), u64::MAX)
        .expect_err("an XOR slot must not wrap past u64::MAX");
        assert!(err.contains("exceeds u64::MAX"), "unexpected error: {err}");
    }

    #[test]
    fn raw_layout_rejects_writes_past_the_end_of_the_account() {
        use super::RawEncoding;

        let mut property = Property::field("tail".to_string());
        property.offset = Some(12);
        property.encoding = Some(RawEncoding::U64);
        let template = raw_template(vec![property]);

        let err = template
            .materialize_raw_layout(
                &[0u8; 16],
                &HashMap::from([("tail".to_string(), json!(1))]),
                0,
            )
            .expect_err("a field crossing the end must be refused");
        assert!(err.contains("exceeds"), "unexpected error: {err}");
    }

    #[test]
    fn raw_layout_serializes_as_a_boolean() {
        let json = serde_json::to_value(raw_template(Vec::new())).expect("serialize raw template");
        assert_eq!(json["rawLayout"], true);
    }

    #[test]
    fn i32_strided_writes_every_slot_and_nothing_between() {
        use super::RawEncoding;
        let mut property = Property::field("ticks".to_string());
        property.offset = Some(4);
        property.encoding = Some(RawEncoding::I32Strided {
            count: 3,
            stride: 16,
        });
        let template = raw_template(vec![property]);

        let out = template
            .materialize_raw_layout(
                &[0u8; 64],
                &HashMap::from([("ticks".to_string(), json!(-25_600))]),
                0,
            )
            .expect("strided write");

        for i in 0..3usize {
            let at = 4 + i * 16;
            assert_eq!(
                i32::from_le_bytes(out[at..at + 4].try_into().unwrap()),
                -25_600,
                "slot {i} at offset {at} should carry the value"
            );
        }
        // Everything outside the three four-byte spans must be untouched.
        let written: Vec<usize> = (0..3).flat_map(|i| (4 + i * 16)..(8 + i * 16)).collect();
        for (i, b) in out.iter().enumerate() {
            if !written.contains(&i) {
                assert_eq!(
                    *b, 0,
                    "byte {i} lies between strided slots and must not change"
                );
            }
        }
    }

    #[test]
    fn u64_strided_writes_every_slot_and_nothing_between() {
        use super::{Property, RawEncoding};
        let mut property = Property::field("values".to_string());
        property.offset = Some(8);
        property.encoding = Some(RawEncoding::U64Strided {
            count: 4,
            stride: 16,
        });
        let template = raw_template(vec![property]);

        let original = vec![0xa5; 80];
        let out = template
            .materialize_raw_layout(
                &original,
                &HashMap::from([("values".to_string(), json!(50_000))]),
                0,
            )
            .expect("strided write");

        let expected_bytes = 50_000u64.to_le_bytes();
        let expected_indices: std::collections::BTreeSet<_> = (0..4)
            .flat_map(|i| {
                let at = 8 + i * 16;
                at..at + 8
            })
            .collect();
        for i in 0..out.len() {
            if expected_indices.contains(&i) {
                let at = 8 + ((i - 8) / 16) * 16;
                assert_eq!(out[i], expected_bytes[i - at]);
            } else {
                assert_eq!(out[i], original[i], "unexpected write at byte {i}");
            }
        }
    }

    #[test]
    fn i32_strided_rejects_a_run_that_leaves_the_account() {
        use super::RawEncoding;
        let mut property = Property::field("ticks".to_string());
        property.offset = Some(4);
        property.encoding = Some(RawEncoding::I32Strided {
            count: 3,
            stride: 16,
        });
        let template = raw_template(vec![property]);
        let err = template
            .materialize_raw_layout(
                &[0u8; 32],
                &HashMap::from([("ticks".to_string(), json!(1))]),
                0,
            )
            .expect_err("a run crossing the end must be refused");
        assert!(err.contains("exceeds"), "unexpected error: {err}");
    }

    #[test]
    fn raw_layout_rejects_self_overlapping_strided_writes() {
        use super::RawEncoding;

        let mut property = Property::field("ticks".to_string());
        property.offset = Some(4);
        property.encoding = Some(RawEncoding::I32Strided {
            count: 2,
            stride: 2,
        });
        let template = raw_template(vec![property]);

        let err = template
            .validate_raw_layout()
            .expect_err("a stride smaller than the encoded width must be rejected");
        assert!(err.contains("smaller than its 4 byte width"), "{err}");
    }

    #[test]
    fn raw_layout_rejects_overlaps_between_properties() {
        use super::RawEncoding;

        let mut amount = Property::field("amount".to_string());
        amount.offset = Some(16);
        amount.encoding = Some(RawEncoding::U64);

        let mut ticks = Property::field("ticks".to_string());
        ticks.offset = Some(4);
        ticks.encoding = Some(RawEncoding::I32Strided {
            count: 3,
            stride: 8,
        });

        let template = raw_template(vec![amount, ticks]);
        let err = template
            .validate_raw_layout()
            .expect_err("different properties must not target the same bytes");
        assert!(err.contains("'ticks'"), "{err}");
        assert!(err.contains("'amount'"), "{err}");
        assert!(err.contains("overlap"), "{err}");

        let err = template
            .materialize_raw_layout(
                &[0u8; 32],
                &HashMap::from([
                    ("amount".to_string(), json!(1)),
                    ("ticks".to_string(), json!(2)),
                ]),
                0,
            )
            .expect_err("materialization must reject an unvalidated overlapping template");
        assert!(err.contains("overlap"), "{err}");
    }

    #[test]
    fn raw_layout_allows_adjacent_properties() {
        use super::RawEncoding;

        let mut first = Property::field("first".to_string());
        first.offset = Some(0);
        first.encoding = Some(RawEncoding::U64);

        let mut second = Property::field("second".to_string());
        second.offset = Some(8);
        second.encoding = Some(RawEncoding::U64);

        raw_template(vec![first, second])
            .validate_raw_layout()
            .expect("adjacent half-open byte ranges do not overlap");
    }

    #[test]
    fn raw_layout_rejects_duplicate_and_empty_property_paths() {
        use super::RawEncoding;

        let property = |path: &str, offset| {
            let mut property = Property::field(path.to_string());
            property.offset = Some(offset);
            property.encoding = Some(RawEncoding::U64);
            property
        };

        let duplicate = raw_template(vec![property("value", 0), property("value", 8)]);
        let err = duplicate
            .validate_raw_layout()
            .expect_err("duplicate paths make one property unreachable");
        assert!(err.contains("defined more than once"), "{err}");

        let empty = raw_template(vec![property(" ", 0)]);
        let err = empty
            .validate_raw_layout()
            .expect_err("blank property paths must be rejected");
        assert!(err.contains("must not be empty"), "{err}");
    }

    #[test]
    fn raw_layout_validates_selector_properties() {
        use super::{ConstantDefinition, RawEncoding};

        let selector = Property::constant_ref("market".to_string(), "markets".to_string());
        let mut valid = raw_template(vec![selector.clone()]);
        valid.constants.insert(
            "markets".to_string(),
            ConstantDefinition {
                label: "Market".to_string(),
                description: None,
                options: Vec::new(),
            },
        );
        valid
            .validate_raw_layout()
            .expect("a selector referencing a declared constant is valid");

        let unknown = raw_template(vec![selector]);
        let err = unknown
            .validate_raw_layout()
            .expect_err("a selector must reference a declared constant");
        assert!(err.contains("unknown constant 'markets'"), "{err}");

        let mut writable_selector = Property::constant_ref("market", "markets");
        writable_selector.offset = Some(0);
        writable_selector.encoding = Some(RawEncoding::Bytes32);
        let mut invalid = raw_template(vec![writable_selector]);
        invalid.constants = valid.constants;
        let err = invalid
            .validate_raw_layout()
            .expect_err("a selector must not also write account bytes");
        assert!(
            err.contains("must not define an offset or encoding"),
            "{err}"
        );
    }

    #[test]
    fn u16_be_ref_rejects_out_of_range_values() {
        let seed = PdaSeed::U16BeRef("index".to_string());
        let values = HashMap::from([("index".to_string(), json!(70_000))]);

        assert_eq!(seed.to_bytes(Some(&values)), None);
    }

    #[test]
    fn u16_be_ref_encodes_in_range_values() {
        let seed = PdaSeed::U16BeRef("index".to_string());
        let values = HashMap::from([("index".to_string(), json!(513))]);

        assert_eq!(seed.to_bytes(Some(&values)), Some(vec![2, 1]));
    }

    #[test]
    fn u16_be_ref_encodes_decimal_strings() {
        let seed = PdaSeed::U16BeRef("index".to_string());
        let values = HashMap::from([("index".to_string(), json!("513"))]);

        assert_eq!(seed.to_bytes(Some(&values)), Some(vec![2, 1]));
    }

    #[test]
    fn u16_be_ref_rejects_strings_that_are_not_a_u16() {
        let seed = PdaSeed::U16BeRef("index".to_string());

        for value in [json!("65536"), json!("abc"), json!("-1"), json!("")] {
            let values = HashMap::from([("index".to_string(), value.clone())]);
            assert_eq!(seed.to_bytes(Some(&values)), None, "value {value}");
        }
    }

    #[test]
    fn u16_be_ref_rejects_values_that_are_not_an_integer() {
        let seed = PdaSeed::U16BeRef("index".to_string());

        for value in [json!(1.5), json!(true), json!(null), json!([1]), json!({})] {
            let values = HashMap::from([("index".to_string(), value.clone())]);
            assert_eq!(seed.to_bytes(Some(&values)), None, "value {value}");
        }
    }

    /// Studio and MCP clients read `type`, `source` and `value_type` as flat keys of a property.
    #[test]
    fn property_kind_keeps_its_json_shape() {
        use super::PropertyKind;

        let dynamic_ref = Property {
            kind: PropertyKind::DynamicRef {
                source: "list_phoenix_markets".to_string(),
            },
            ..Property::field("symbol")
        };
        let input = Property {
            kind: PropertyKind::Input {
                value_type: anchor_lang_idl::types::IdlType::String,
            },
            ..Property::field("target_ticks")
        };
        let cases = [
            (
                Property::field("liquidity"),
                json!({"path": "liquidity", "type": "field"}),
            ),
            (
                Property::constant_ref("mint", "token_mint"),
                json!({"path": "mint", "type": "constant_ref", "constant": "token_mint"}),
            ),
            (
                dynamic_ref,
                json!({"path": "symbol", "type": "dynamic_ref", "source": "list_phoenix_markets"}),
            ),
            (
                input,
                json!({"path": "target_ticks", "type": "input", "value_type": "string"}),
            ),
        ];

        for (property, expected) in cases {
            assert_eq!(serde_json::to_value(&property).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<Property>(expected).unwrap(),
                property
            );
        }
    }

    #[test]
    fn a_dynamic_ref_without_a_source_or_an_input_without_a_type_is_rejected() {
        use super::YamlProperty;

        for (kind, error) in [
            ("dynamic_ref", "a dynamic_ref needs a source"),
            ("input", "an input needs a value_type"),
        ] {
            let yaml = YamlProperty::Full {
                path: "value".to_string(),
                kind: Some(kind.to_string()),
                label: None,
                description: None,
                constant: None,
                offset: None,
                encoding: None,
                source: None,
                value_type: None,
            };

            assert_eq!(
                Property::try_from(yaml),
                Err(format!("property 'value': {error}"))
            );
        }
    }

    #[test]
    fn keep_alive_is_absent_unless_given() {
        let instance = |keep_alive: Option<serde_json::Value>| {
            let mut value = json!({
                "id": "o", "templateId": "t", "values": {}, "scenarioRelativeSlot": 0,
                "enabled": true, "account": { "pubkey": "11111111111111111111111111111111" }
            });
            if let Some(keep_alive) = keep_alive {
                value["keepAlive"] = keep_alive;
            }
            serde_json::from_value::<super::OverrideInstance>(value).unwrap()
        };

        let absent = instance(None);
        assert_eq!(absent.keep_alive, None);
        assert!(
            serde_json::to_value(&absent)
                .unwrap()
                .get("keepAlive")
                .is_none()
        );

        let off = instance(Some(json!([])));
        assert!(off.turns_keep_alive_off());
        assert_eq!(serde_json::to_value(&off).unwrap()["keepAlive"], json!([]));

        assert!(!absent.turns_keep_alive_off());
        for unsupported in [
            json!(null),
            json!(false),
            json!({}),
            json!("off"),
            json!([{}]),
        ] {
            assert!(
                !instance(Some(unsupported.clone())).turns_keep_alive_off(),
                "{unsupported} must act as if the field were absent"
            );
        }
    }
}
