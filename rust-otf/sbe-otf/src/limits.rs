//! Resource bounds of schema loading. A schema may come from a registry or another untrusted
//! source: every bound is checked before the work or allocation it protects.

/// Bounds applied by [`crate::SbeIr::from_xml_with_limits`]. The defaults leave about an
/// order of magnitude above large production schemas (≈ 100 templates, ≈ 750 leaf fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbeLimits {
    /// Size of the XML document, checked before parsing.
    pub max_schema_bytes: usize,
    /// `roxmltree` node limit (elements, attributes, text...).
    pub max_xml_nodes: u32,
    /// Nesting depth: composites, groups and `ref`/named-type chains, counted together.
    /// Bounds every recursion of the loader, the plan compiler and the encoder.
    pub max_depth: u32,
    /// Leaf columns of one type or one template (groups included).
    pub max_leaves_per_template: u64,
    /// Templates (`message`) per schema.
    pub max_templates: usize,
    /// IR nodes materialised in total (resolved types are copied to each use site, so this
    /// bounds the IR and plan memory against reference fan-out).
    pub max_ir_nodes: u64,
    /// Length of any name, in bytes.
    pub max_name_bytes: usize,
    /// `length` of a `<type>` (array items or characters).
    pub max_array_length: u32,
    /// Encoded length of a block (message root or group entry) or of a composite. 65 535 is
    /// the reach of the usual `uint16` `blockLength`.
    pub max_block_length: u32,
}

impl Default for SbeLimits {
    fn default() -> Self {
        SbeLimits {
            max_schema_bytes: 4 << 20,
            max_xml_nodes: 1_000_000,
            max_depth: 32,
            max_leaves_per_template: 10_000,
            max_templates: 1_000,
            max_ir_nodes: 1_000_000,
            max_name_bytes: 256,
            max_array_length: 65_535,
            max_block_length: 65_535,
        }
    }
}
