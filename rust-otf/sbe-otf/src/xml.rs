//! `sbe:messageSchema` XML → [`SbeIr`], following sbe-tool 1.42.0 (`XmlSchemaParser`,
//! `Message.computeAndValidateOffsets`, `CompositeType.checkForValidOffsets`) and its XSD.
//!
//! Never stricter than sbe-tool on what it accepts (it only warns on duplicate type names,
//! duplicate enum values or set bits, unusual length/count widths, non-identifier names),
//! except: duplicate enum value names and set choice names, which would make ambiguous or
//! duplicate columns, are errors; and every bound of [`SbeLimits`] applies.

use std::collections::{BTreeMap, BTreeSet};

use roxmltree::{Document, Node, ParsingOptions};

use crate::error::{SbeIrError, SbeIrErrorKind as K};
use crate::ir::*;
use crate::limits::SbeLimits;
use crate::primitive::{ByteOrder, PrimValue, Primitive};

type Result<T> = std::result::Result<T, SbeIrError>;

pub(crate) fn parse(xml: &str, limits: &SbeLimits) -> Result<SbeIr> {
    if xml.len() > limits.max_schema_bytes {
        return Err(SbeIrError {
            kind: K::LimitExceeded {
                what: "schema bytes",
                limit: limits.max_schema_bytes as u64,
            },
            path: String::new(),
            pos: None,
        });
    }
    // Explicit options: no DTD (hence no entity expansion), bounded node count.
    let opts = ParsingOptions {
        allow_dtd: false,
        nodes_limit: limits.max_xml_nodes,
        ..ParsingOptions::default()
    };
    let doc = Document::parse_with_options(xml, opts).map_err(|e| SbeIrError {
        kind: K::Xml(e.to_string()),
        path: String::new(),
        pos: None,
    })?;
    let root = doc.root_element();
    if root.tag_name().name() != "messageSchema" {
        return Err(err(
            root,
            "",
            K::NotAMessageSchema(root.tag_name().name().to_owned()),
        ));
    }
    let path = "messageSchema";
    // sbe-tool (`MessageSchema`): `id` mandatory, `version` defaults to 0.
    let id =
        parse_u16(root, "id", path)?.ok_or_else(|| err(root, path, K::MissingAttribute("id")))?;
    let version = parse_u16(root, "version", path)?.unwrap_or(0);
    let mut p = Parser {
        top: BTreeMap::new(),
        resolved: BTreeMap::new(),
        resolving: Vec::new(),
        schema_version: version,
        limits: *limits,
        stack: 0,
        group_depth: 0,
        nodes: 0,
    };

    let mut message_nodes = Vec::new();
    for child in root.children().filter(Node::is_element) {
        match child.tag_name().name() {
            "types" => {
                for t in child.children().filter(Node::is_element) {
                    let kind = t.tag_name().name();
                    if !matches!(kind, "type" | "composite" | "enum" | "set") {
                        return Err(err(t, "types", K::UnsupportedElement(kind.to_owned())));
                    }
                    let name = req_attr(t, "name", "types")?;
                    p.check_name(t, name, "types")?;
                    // sbe-tool only warns on a duplicate name: it registers types, then
                    // composites, enums and sets (`XmlSchemaParser.findTypes`), the last
                    // registration winning. Same outcome here.
                    let prio = |k: &str| {
                        ["type", "composite", "enum", "set"]
                            .iter()
                            .position(|x| *x == k)
                    };
                    let keep_old = p
                        .top
                        .get(name)
                        .is_some_and(|old| prio(old.tag_name().name()) > prio(kind));
                    if !keep_old {
                        p.top.insert(name.to_owned(), t);
                    }
                }
            }
            "message" => {
                if message_nodes.len() >= limits.max_templates {
                    return Err(err(
                        child,
                        path,
                        K::LimitExceeded {
                            what: "templates",
                            limit: limits.max_templates as u64,
                        },
                    ));
                }
                message_nodes.push(child)
            }
            other => {
                let tag = match child.tag_name().namespace() {
                    Some(ns) if ns.contains("XInclude") => {
                        format!("xi:{other} (XInclude is not supported)")
                    }
                    _ => other.to_owned(),
                };
                return Err(err(child, path, K::UnsupportedElement(tag)));
            }
        }
    }

    // Every declared type is resolved, used or not, as sbe-tool does.
    let names: Vec<String> = p.top.keys().cloned().collect();
    for name in &names {
        p.top_type(name, root, path)?;
    }

    let header_type = attr(root, "headerType")
        .unwrap_or(DEFAULT_HEADER_TYPE)
        .to_owned();
    let header = match p.resolved.get(&header_type) {
        Some(TypeIr::Composite(c)) => c.clone(),
        Some(_) => {
            return Err(err(
                root,
                path,
                K::BadHeader(format!("{header_type:?} is not a composite")),
            ));
        }
        None => return Err(err(root, path, K::UnknownType(header_type))),
    };
    let header_layout = header_layout(&header).map_err(|m| err(root, path, K::BadHeader(m)))?;
    // A value its header field cannot carry makes every message unencodable.
    let fits = |what: &str, f: SizeField, v: u32| {
        if u64::from(v) > size_max(f) {
            Err(err(
                root,
                path,
                K::BadHeader(format!(
                    "{what} {v} does not fit the {} header field",
                    f.primitive
                )),
            ))
        } else {
            Ok(())
        }
    };
    fits("schema id", header_layout.schema_id, u32::from(id))?;
    fits("version", header_layout.version, u32::from(version))?;

    let mut messages = BTreeMap::new();
    let mut message_names = BTreeSet::new();
    for m in message_nodes {
        let msg = p.message(m)?;
        fits("template id", header_layout.template_id, u32::from(msg.id))
            .and_then(|()| {
                fits(
                    "blockLength",
                    header_layout.block_length,
                    msg.block.block_length,
                )
            })
            .map_err(|e| SbeIrError {
                path: format!("{path}.{}", msg.name),
                ..e
            })?;
        if !message_names.insert(msg.name.clone()) {
            return Err(err(m, path, K::DuplicateMessageName(msg.name)));
        }
        if messages.contains_key(&msg.id) {
            return Err(err(m, path, K::DuplicateTemplateId(msg.id)));
        }
        messages.insert(msg.id, msg);
    }
    if messages.is_empty() {
        return Err(err(root, path, K::NoMessage));
    }

    let byte_order = match attr(root, "byteOrder").map(str::trim) {
        None | Some("littleEndian") => ByteOrder::LittleEndian,
        Some("bigEndian") => ByteOrder::BigEndian,
        Some(v) => {
            return Err(err(
                root,
                path,
                invalid("byteOrder", v, "expected littleEndian or bigEndian"),
            ));
        }
    };

    Ok(SbeIr {
        package: attr(root, "package").unwrap_or_default().to_owned(),
        id,
        version,
        semantic_version: attr(root, "semanticVersion").map(str::to_owned),
        description: attr(root, "description").map(str::to_owned),
        byte_order,
        header_type,
        header,
        header_layout,
        types: p.resolved,
        messages,
    })
}

struct Parser<'a, 'input> {
    top: BTreeMap<String, Node<'a, 'input>>,
    resolved: BTreeMap<String, TypeIr>,
    resolving: Vec<String>,
    schema_version: u16,
    limits: SbeLimits,
    /// Loader recursion depth (inline composites, unresolved `ref` chains): a stack guard
    /// only. The IR depth is bounded by type heights and `group_depth`, whatever the
    /// resolution order.
    stack: u32,
    /// Group nesting of the block being parsed.
    group_depth: u32,
    /// IR nodes materialised so far.
    nodes: u64,
}

impl<'a, 'input> Parser<'a, 'input> {
    /// Resolves a top-level type by name (memoised, cycle-checked).
    fn top_type(&mut self, name: &str, at: Node, path: &str) -> Result<TypeIr> {
        if let Some(t) = self.resolved.get(name) {
            // Charged before the copy: reference fan-out cannot blow up memory.
            let n = t.node_count();
            self.charge(n, at, path)?;
            return self
                .resolved
                .get(name)
                .cloned()
                .ok_or_else(|| err(at, path, K::UnknownType(name.to_owned())));
        }
        let Some(node) = self.top.get(name).copied() else {
            return Err(err(at, path, K::UnknownType(name.to_owned())));
        };
        if self.resolving.iter().any(|n| n == name) {
            return Err(err(at, path, K::CircularRef(name.to_owned())));
        }
        self.enter(at, path)?;
        self.resolving.push(name.to_owned());
        let t = self.type_node(node, &format!("types/{name}"));
        self.resolving.pop();
        self.stack -= 1;
        let t = t?;
        self.charge(t.node_count(), at, path)?;
        self.resolved.insert(name.to_owned(), t.clone());
        Ok(t)
    }

    /// Stack guard. Each IR level costs at most two loader frames (`top_type` then
    /// `composite`), so the height check always fires first on an accepted path.
    fn enter(&mut self, at: Node, path: &str) -> Result<()> {
        if self.stack >= 2 * self.limits.max_depth + 4 {
            return Err(self.depth_error(at, path));
        }
        self.stack += 1;
        Ok(())
    }

    fn check_block_length(&self, len: u32, at: Node, path: &str) -> Result<()> {
        if len > self.limits.max_block_length {
            return Err(self.limit(
                at,
                path,
                "block length",
                u64::from(self.limits.max_block_length),
            ));
        }
        Ok(())
    }

    fn depth_error(&self, at: Node, path: &str) -> SbeIrError {
        self.limit(at, path, "nesting depth", u64::from(self.limits.max_depth))
    }

    /// IR depth at a use site: enclosing groups plus the type height.
    fn check_depth(&self, height: u32, at: Node, path: &str) -> Result<()> {
        if self.group_depth.saturating_add(height) > self.limits.max_depth {
            return Err(self.depth_error(at, path));
        }
        Ok(())
    }

    fn charge(&mut self, n: u64, at: Node, path: &str) -> Result<()> {
        self.nodes = self.nodes.saturating_add(n);
        if self.nodes > self.limits.max_ir_nodes {
            return Err(self.limit(at, path, "IR nodes", self.limits.max_ir_nodes));
        }
        Ok(())
    }

    fn check_leaves(&self, leaves: u64, at: Node, path: &str) -> Result<()> {
        if leaves > self.limits.max_leaves_per_template {
            return Err(self.limit(
                at,
                path,
                "leaf columns",
                self.limits.max_leaves_per_template,
            ));
        }
        Ok(())
    }

    fn limit(&self, at: Node, path: &str, what: &'static str, limit: u64) -> SbeIrError {
        err(at, path, K::LimitExceeded { what, limit })
    }

    /// Any non-empty name of bounded length: sbe-tool only warns on names that are not valid
    /// identifiers in its target languages (`XmlSchemaParser.checkForValidName`).
    fn check_name(&self, node: Node, name: &str, path: &str) -> Result<()> {
        if name.is_empty() {
            return Err(err(node, path, K::InvalidName(name.to_owned())));
        }
        if name.len() > self.limits.max_name_bytes {
            return Err(self.limit(node, path, "name bytes", self.limits.max_name_bytes as u64));
        }
        Ok(())
    }

    /// Type of a field or of an enum/set `encodingType`: user type, else built-in primitive.
    fn named_or_primitive(&mut self, name: &str, at: Node, path: &str) -> Result<TypeIr> {
        if self.top.contains_key(name) {
            return self.top_type(name, at, path);
        }
        match Primitive::parse(name) {
            Some(p) => Ok(TypeIr::Encoded(EncodedType {
                meta: TypeMeta {
                    name: name.to_owned(),
                    declared_name: name.to_owned(),
                    ..TypeMeta::default()
                },
                primitive: p,
                length: 1,
                null_value: None,
                min_value: None,
                max_value: None,
                character_encoding: (p == Primitive::Char).then(|| "US-ASCII".to_owned()),
                constant: None,
                value_ref: None,
            })),
            None => Err(err(at, path, K::UnknownType(name.to_owned()))),
        }
    }

    fn type_node(&mut self, node: Node, path: &str) -> Result<TypeIr> {
        let t = match node.tag_name().name() {
            "type" => TypeIr::Encoded(self.encoded(node, path)?),
            "enum" => TypeIr::Enum(self.enum_type(node, path)?),
            "set" => TypeIr::Set(self.set_type(node, path)?),
            "composite" => TypeIr::Composite(self.composite(node, path)?),
            other => return Err(err(node, path, K::UnsupportedElement(other.to_owned()))),
        };
        self.check_since(node, path, t.meta().since_version)?;
        Ok(t)
    }

    fn meta(&self, node: Node, path: &str) -> Result<TypeMeta> {
        let name = req_attr(node, "name", path)?;
        self.check_name(node, name, path)?;
        let presence = match attr(node, "presence") {
            None => Presence::Required,
            Some(v) => Presence::parse(v).ok_or_else(|| {
                err(
                    node,
                    path,
                    invalid("presence", v, "expected required, optional or constant"),
                )
            })?,
        };
        Ok(TypeMeta {
            name: name.to_owned(),
            declared_name: name.to_owned(),
            presence,
            since_version: parse_u16(node, "sinceVersion", path)?.unwrap_or(0),
            deprecated: parse_u16(node, "deprecated", path)?,
            offset_attr: parse_u32(node, "offset", path)?,
            semantic_type: attr(node, "semanticType").map(str::to_owned),
            description: attr(node, "description").map(str::to_owned),
        })
    }

    fn encoded(&mut self, node: Node, path: &str) -> Result<EncodedType> {
        let meta = self.meta(node, path)?;
        let prim_s = req_attr(node, "primitiveType", path)?;
        let primitive = Primitive::parse(prim_s.trim()).ok_or_else(|| {
            err(
                node,
                path,
                invalid("primitiveType", prim_s, "unknown primitive"),
            )
        })?;
        let length_attr = parse_u32(node, "length", path)?;
        let mut length = length_attr.unwrap_or(1);
        let parse_lit = |a: &'static str| -> Result<Option<PrimValue>> {
            attr(node, a)
                .map(|v| {
                    primitive
                        .parse_value(v)
                        .map_err(|r| err(node, path, invalid(a, v, &r)))
                })
                .transpose()
        };
        let null_value = parse_lit("nullValue")?;
        let min_value = parse_lit("minValue")?;
        let max_value = parse_lit("maxValue")?;
        let character_encoding = match attr(node, "characterEncoding") {
            Some(e) => Some(e.trim().to_owned()),
            None => (primitive == Primitive::Char).then(|| "US-ASCII".to_owned()),
        };
        let value_ref = attr(node, "valueRef").map(str::to_owned);
        let constant = if meta.presence == Presence::Constant {
            Some(match &value_ref {
                Some(r) => {
                    let (enum_name, raw) = self.value_ref(node, path, r)?;
                    if self.enum_encoding(&enum_name, node, path)? != primitive {
                        return Err(err(
                            node,
                            path,
                            K::BadConstant(format!("valueRef {r} does not match {primitive}")),
                        ));
                    }
                    prim_const(primitive, raw)
                }
                None => {
                    let text = node.text().map(str::trim).unwrap_or_default();
                    if text.is_empty() {
                        return Err(err(
                            node,
                            path,
                            K::BadConstant("constant type without a value".into()),
                        ));
                    }
                    if primitive == Primitive::Char {
                        if !text.is_ascii() {
                            return Err(err(
                                node,
                                path,
                                K::BadConstant("non-ASCII char constant".into()),
                            ));
                        }
                        let n = text.len() as u32;
                        match length_attr {
                            Some(l) if l < n => {
                                return Err(err(
                                    node,
                                    path,
                                    K::BadConstant(format!("length {l} below the value {text:?}")),
                                ));
                            }
                            Some(_) => {}
                            None => length = n,
                        }
                        ConstValue::Chars(text.as_bytes().to_vec())
                    } else {
                        ConstValue::Prim(
                            primitive
                                .parse_value(text)
                                .map_err(|r| err(node, path, K::BadConstant(r)))?,
                        )
                    }
                }
            })
        } else {
            if value_ref.is_some() {
                return Err(err(
                    node,
                    path,
                    K::BadConstant("valueRef requires presence=\"constant\"".into()),
                ));
            }
            None
        };
        if length > self.limits.max_array_length {
            return Err(self.limit(
                node,
                path,
                "array length",
                u64::from(self.limits.max_array_length),
            ));
        }
        if primitive.size().checked_mul(length).is_none() {
            return Err(err(node, path, K::TooLarge));
        }
        Ok(EncodedType {
            meta,
            primitive,
            length,
            null_value,
            min_value,
            max_value,
            character_encoding,
            constant,
            value_ref,
        })
    }

    /// `Enum.Value` → (enum name, raw value).
    fn value_ref(&mut self, node: Node, path: &str, r: &str) -> Result<(String, PrimValue)> {
        let bad = |m: String| err(node, path, K::BadConstant(m));
        let (enum_name, value_name) = r
            .split_once('.')
            .ok_or_else(|| bad(format!("valueRef {r:?} is not Enum.Value")))?;
        let TypeIr::Enum(e) = self.top_type(enum_name, node, path)? else {
            return Err(bad(format!("valueRef {r:?}: {enum_name} is not an enum")));
        };
        let v = e
            .values
            .iter()
            .find(|v| v.name == value_name)
            .ok_or_else(|| bad(format!("valueRef {r:?}: no such value")))?;
        Ok((enum_name.to_owned(), v.value))
    }

    fn enum_encoding(&mut self, enum_name: &str, node: Node, path: &str) -> Result<Primitive> {
        match self.top_type(enum_name, node, path)? {
            TypeIr::Enum(e) => Ok(e.encoding),
            _ => Err(err(
                node,
                path,
                K::BadConstant(format!("{enum_name} is not an enum")),
            )),
        }
    }

    /// `encodingType` of an enum or set: a primitive, or a top-level `<type>` of length 1.
    fn encoding_type(
        &mut self,
        node: Node,
        path: &str,
    ) -> Result<(Primitive, Option<EncodedType>)> {
        let name = req_attr(node, "encodingType", path)?.trim();
        if !self.top.contains_key(name)
            && let Some(p) = Primitive::parse(name)
        {
            return Ok((p, None));
        }
        match self.top.get(name).map(|n| n.tag_name().name()) {
            Some("type") => {}
            _ => {
                return Err(err(
                    node,
                    path,
                    invalid("encodingType", name, "not a primitive nor a <type>"),
                ));
            }
        }
        let TypeIr::Encoded(t) = self.top_type(name, node, path)? else {
            return Err(err(
                node,
                path,
                invalid("encodingType", name, "not a <type>"),
            ));
        };
        if t.length != 1 || t.constant.is_some() {
            return Err(err(
                node,
                path,
                invalid("encodingType", name, "must have length 1, not constant"),
            ));
        }
        Ok((t.primitive, Some(t)))
    }

    fn enum_type(&mut self, node: Node, path: &str) -> Result<EnumType> {
        let meta = self.meta(node, path)?;
        let path = &format!("{path}/{}", meta.name);
        let (encoding, named) = self.encoding_type(node, path)?;
        if encoding.is_float() {
            return Err(err(
                node,
                path,
                K::BadEnum("floating-point encodingType".into()),
            ));
        }
        let null_value = match attr(node, "nullValue") {
            Some(v) => encoding
                .parse_value(v)
                .map_err(|r| err(node, path, invalid("nullValue", v, &r)))?,
            None => named
                .as_ref()
                .and_then(|t| t.null_value)
                .unwrap_or_else(|| encoding.default_null()),
        };
        let lo = named
            .as_ref()
            .and_then(|t| t.min_value)
            .unwrap_or_else(|| encoding.default_min());
        let hi = named
            .as_ref()
            .and_then(|t| t.max_value)
            .unwrap_or_else(|| encoding.default_max());
        let mut values = Vec::new();
        let mut names = BTreeSet::new();
        for v in node.children().filter(Node::is_element) {
            if v.tag_name().name() != "validValue" {
                return Err(err(
                    v,
                    path,
                    K::UnsupportedElement(v.tag_name().name().to_owned()),
                ));
            }
            let name = req_attr(v, "name", path)?;
            self.check_name(v, name, path)?;
            let text = v.text().unwrap_or_default();
            let value = encoding
                .parse_value(text)
                .map_err(|r| err(v, path, K::BadEnum(format!("{name}: {r}"))))?;
            if encoding != Primitive::Char {
                let x = value.as_i128();
                if x == null_value.as_i128() {
                    return Err(err(
                        v,
                        path,
                        K::BadEnum(format!("{name} uses the null value")),
                    ));
                }
                if x < lo.as_i128() || x > hi.as_i128() {
                    return Err(err(
                        v,
                        path,
                        K::BadEnum(format!("{name} outside the encoding range")),
                    ));
                }
            }
            if !names.insert(name.to_owned()) {
                return Err(err(v, path, K::DuplicateName(name.to_owned())));
            }
            let since_version = parse_u16(v, "sinceVersion", path)?.unwrap_or(0);
            self.check_since(v, path, since_version)?;
            values.push(ValidValue {
                name: name.to_owned(),
                value,
                since_version,
                deprecated: parse_u16(v, "deprecated", path)?,
                description: attr(v, "description").map(str::to_owned),
            });
        }
        if values.is_empty() {
            return Err(err(node, path, K::BadEnum("no validValue".into())));
        }
        Ok(EnumType {
            meta,
            encoding,
            encoding_presence: named
                .as_ref()
                .map_or(Presence::Required, |t| t.meta.presence),
            encoding_type_name: named.map(|t| t.meta.name),
            null_value,
            values,
        })
    }

    fn set_type(&mut self, node: Node, path: &str) -> Result<SetType> {
        let meta = self.meta(node, path)?;
        let path = &format!("{path}/{}", meta.name);
        let (encoding, named) = self.encoding_type(node, path)?;
        // sbe-tool (`SetType`) takes uint8..uint64 as a direct primitive, and any primitive
        // only through a named <type>.
        if encoding.is_float() || (named.is_none() && !encoding.is_unsigned_int()) {
            return Err(err(
                node,
                path,
                K::BadSet(format!("encodingType {encoding} is not allowed")),
            ));
        }
        let mut choices = Vec::new();
        let mut names = BTreeSet::new();
        for c in node.children().filter(Node::is_element) {
            if c.tag_name().name() != "choice" {
                return Err(err(
                    c,
                    path,
                    K::UnsupportedElement(c.tag_name().name().to_owned()),
                ));
            }
            let name = req_attr(c, "name", path)?;
            self.check_name(c, name, path)?;
            let text = c.text().unwrap_or_default().trim();
            let bit: u8 = text
                .parse()
                .ok()
                .filter(|b| u32::from(*b) < encoding.size() * 8)
                .ok_or_else(|| {
                    err(
                        c,
                        path,
                        K::BadSet(format!("{name}: bit {text:?} out of range")),
                    )
                })?;
            if !names.insert(name.to_owned()) {
                return Err(err(c, path, K::DuplicateName(name.to_owned())));
            }
            let since_version = parse_u16(c, "sinceVersion", path)?.unwrap_or(0);
            self.check_since(c, path, since_version)?;
            choices.push(Choice {
                name: name.to_owned(),
                bit,
                since_version,
                deprecated: parse_u16(c, "deprecated", path)?,
                description: attr(c, "description").map(str::to_owned),
            });
        }
        if choices.is_empty() {
            return Err(err(node, path, K::BadSet("no choice".into())));
        }
        Ok(SetType {
            meta,
            encoding,
            encoding_type_name: named.map(|t| t.meta.name),
            choices,
        })
    }

    fn composite(&mut self, node: Node, path: &str) -> Result<CompositeType> {
        self.enter(node, path)?;
        let c = self.composite_inner(node, path);
        self.stack -= 1;
        c
    }

    fn composite_inner(&mut self, node: Node, path: &str) -> Result<CompositeType> {
        let meta = self.meta(node, path)?;
        let path = &format!("{path}/{}", meta.name);
        let mut members: Vec<CompositeMember> = Vec::new();
        let mut names = BTreeSet::new();
        let mut offset: u32 = 0;
        let mut leaves: u64 = 0;
        for m in node.children().filter(Node::is_element) {
            let ty = match m.tag_name().name() {
                "type" | "enum" | "set" | "composite" => self.type_node(m, path)?,
                "ref" => {
                    let name = req_attr(m, "name", path)?;
                    self.check_name(m, name, path)?;
                    let target = req_attr(m, "type", path)?;
                    let mut t = self.top_type(target, m, path)?;
                    let offset_attr = parse_u32(m, "offset", path)?;
                    let since = parse_u16(m, "sinceVersion", path)?;
                    let tm = t.meta_mut();
                    tm.name = name.to_owned();
                    if offset_attr.is_some() {
                        tm.offset_attr = offset_attr;
                    }
                    if let Some(s) = since {
                        self.check_since(m, path, s)?;
                        tm.since_version = s;
                    }
                    t
                }
                other => {
                    return Err(err(
                        m,
                        path,
                        K::UnsupportedElement(format!("{other} inside a composite")),
                    ));
                }
            };
            let name = ty.meta().name.clone();
            if !names.insert(name.clone()) {
                return Err(err(m, path, K::DuplicateName(name)));
            }
            if let Some(o) = ty.meta().offset_attr {
                if o < offset {
                    return Err(err(
                        m,
                        path,
                        K::Overlap {
                            name,
                            offset: o,
                            min: offset,
                        },
                    ));
                }
                offset = o;
            }
            let at = offset;
            offset = offset
                .checked_add(ty.encoded_length())
                .ok_or_else(|| err(m, path, K::TooLarge))?;
            leaves += ty.leaf_count();
            self.check_leaves(leaves, m, path)?;
            members.push(CompositeMember { offset: at, ty });
        }
        if members.is_empty() {
            return Err(err(node, path, K::BadFieldType("empty composite".into())));
        }
        if meta.presence == Presence::Constant {
            return Err(err(
                node,
                path,
                K::BadConstant("a composite cannot be constant".into()),
            ));
        }
        self.check_block_length(offset, node, path)?;
        let height = 1 + members.iter().map(|m| m.ty.height()).max().unwrap_or(0);
        if height > self.limits.max_depth {
            return Err(self.depth_error(node, path));
        }
        Ok(CompositeType {
            meta,
            members,
            encoded_length: offset,
            height,
        })
    }

    fn message(&mut self, node: Node) -> Result<MessageIr> {
        let name = req_attr(node, "name", "messageSchema")?;
        self.check_name(node, name, "messageSchema")?;
        let path = &format!("message {name}");
        let since_version = parse_u16(node, "sinceVersion", path)?.unwrap_or(0);
        self.check_since(node, path, since_version)?;
        let block = self.block(node, path)?;
        self.check_leaves(block.leaf_count(), node, path)?;
        Ok(MessageIr {
            name: name.to_owned(),
            id: parse_u16(node, "id", path)?
                .ok_or_else(|| err(node, path, K::MissingAttribute("id")))?,
            since_version,
            deprecated: parse_u16(node, "deprecated", path)?,
            semantic_type: attr(node, "semanticType").map(str::to_owned),
            description: attr(node, "description").map(str::to_owned),
            block,
        })
    }

    fn block(&mut self, node: Node, path: &str) -> Result<BlockIr> {
        let mut block = BlockIr {
            block_length_attr: parse_u32(node, "blockLength", path)?.filter(|b| *b != 0),
            ..BlockIr::default()
        };
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut offset: u32 = 0;
        for child in node.children().filter(Node::is_element) {
            let kind = child.tag_name().name();
            let name = req_attr(child, "name", path)?;
            self.check_name(child, name, path)?;
            let cpath = &format!("{path} / {kind} {name}");
            let id = parse_u16(child, "id", cpath)?
                .ok_or_else(|| err(child, cpath, K::MissingAttribute("id")))?;
            if !names.insert(name.to_owned()) {
                return Err(err(child, path, K::DuplicateName(name.to_owned())));
            }
            if !ids.insert(id) {
                return Err(err(child, path, K::DuplicateId(format!("id {id}"))));
            }
            match kind {
                "field" => {
                    if !block.groups.is_empty() || !block.data.is_empty() {
                        return Err(err(
                            child,
                            cpath,
                            K::BadOrder("field after a group or data".into()),
                        ));
                    }
                    let mut f = self.field(child, cpath, name, id)?;
                    if let Some(o) = f.offset_attr.filter(|o| *o != 0) {
                        if o < offset {
                            return Err(err(
                                child,
                                cpath,
                                K::Overlap {
                                    name: f.name,
                                    offset: o,
                                    min: offset,
                                },
                            ));
                        }
                        offset = o;
                    }
                    f.offset = offset;
                    offset = offset
                        .checked_add(f.encoded_length)
                        .ok_or_else(|| err(child, cpath, K::TooLarge))?;
                    block.fields.push(f);
                }
                "group" => {
                    if !block.data.is_empty() {
                        return Err(err(child, cpath, K::BadOrder("group after data".into())));
                    }
                    let g = self.group(child, cpath, name, id)?;
                    block.groups.push(g);
                }
                "data" => {
                    let d = self.data(child, cpath, name, id)?;
                    block.data.push(d);
                }
                other => return Err(err(child, path, K::UnsupportedElement(other.to_owned()))),
            }
        }
        block.block_length = match block.block_length_attr {
            Some(declared) if declared < offset => {
                return Err(err(
                    node,
                    path,
                    K::BlockLengthTooSmall {
                        declared,
                        computed: offset,
                    },
                ));
            }
            Some(declared) => declared,
            None => offset,
        };
        self.check_block_length(block.block_length, node, path)?;
        Ok(block)
    }

    fn field(&mut self, node: Node, path: &str, name: &str, id: u16) -> Result<FieldIr> {
        let type_name = req_attr(node, "type", path)?.trim().to_owned();
        let ty = self.named_or_primitive(&type_name, node, path)?;
        self.check_depth(ty.height(), node, path)?;
        let since = parse_u16(node, "sinceVersion", path)?.unwrap_or(0);
        self.check_since(node, path, since)?;
        let tmeta = ty.meta().clone();
        let semantic_type = attr(node, "semanticType").map(str::to_owned);
        if let (Some(f), Some(t)) = (&semantic_type, &tmeta.semantic_type)
            && f != t
        {
            return Err(err(
                node,
                path,
                K::BadFieldType(format!("semanticType {f:?} differs from the type's {t:?}")),
            ));
        }
        let presence = match attr(node, "presence") {
            None => tmeta.presence,
            Some(v) => Presence::parse(v).ok_or_else(|| {
                err(
                    node,
                    path,
                    invalid("presence", v, "expected required, optional or constant"),
                )
            })?,
        };
        let value_ref = attr(node, "valueRef").map(str::to_owned);
        if tmeta.presence == Presence::Constant && presence != Presence::Constant {
            return Err(err(
                node,
                path,
                K::BadConstant(format!("type {type_name} is constant")),
            ));
        }
        let constant = if presence == Presence::Constant {
            Some(self.field_constant(node, path, &ty, value_ref.as_deref())?)
        } else {
            if value_ref.is_some() {
                return Err(err(
                    node,
                    path,
                    K::BadConstant("valueRef requires presence=\"constant\"".into()),
                ));
            }
            None
        };
        let encoded_length = if presence == Presence::Constant {
            0
        } else {
            ty.encoded_length()
        };
        Ok(FieldIr {
            name: name.to_owned(),
            id,
            type_name,
            offset: 0,
            offset_attr: parse_u32(node, "offset", path)?,
            presence,
            constant,
            value_ref,
            since_version: since.max(tmeta.since_version),
            deprecated: parse_u16(node, "deprecated", path)?,
            semantic_type: semantic_type.or(tmeta.semantic_type),
            epoch: attr(node, "epoch").map(str::to_owned),
            time_unit: attr(node, "timeUnit").map(str::to_owned),
            description: attr(node, "description").map(str::to_owned),
            encoded_length,
            ty,
        })
    }

    fn field_constant(
        &mut self,
        node: Node,
        path: &str,
        ty: &TypeIr,
        value_ref: Option<&str>,
    ) -> Result<ConstValue> {
        let bad = |m: String| err(node, path, K::BadConstant(m));
        match (ty, value_ref) {
            (TypeIr::Enum(e), Some(r)) => {
                let (enum_name, raw) = self.value_ref(node, path, r)?;
                if enum_name != e.meta.declared_name {
                    return Err(bad(format!(
                        "valueRef {r} does not name enum {}",
                        e.meta.declared_name
                    )));
                }
                let value_name = r
                    .split_once('.')
                    .map(|(_, v)| v.to_owned())
                    .unwrap_or_default();
                Ok(ConstValue::Enum { value_name, raw })
            }
            (TypeIr::Enum(_), None) => Err(bad("constant enum field without valueRef".into())),
            (TypeIr::Encoded(t), Some(r)) => {
                let (enum_name, raw) = self.value_ref(node, path, r)?;
                if self.enum_encoding(&enum_name, node, path)? != t.primitive || t.length != 1 {
                    return Err(bad(format!(
                        "valueRef {r} does not match type {}",
                        t.meta.name
                    )));
                }
                Ok(prim_const(t.primitive, raw))
            }
            (TypeIr::Encoded(t), None) => t
                .constant
                .clone()
                .ok_or_else(|| bad(format!("type {} has no constant value", t.meta.name))),
            _ => Err(bad("only types and enums can be constant".into())),
        }
    }

    fn group(&mut self, node: Node, path: &str, name: &str, id: u16) -> Result<GroupIr> {
        let since_version = parse_u16(node, "sinceVersion", path)?.unwrap_or(0);
        self.check_since(node, path, since_version)?;
        let dim_name = attr(node, "dimensionType")
            .unwrap_or(DEFAULT_DIMENSION_TYPE)
            .trim()
            .to_owned();
        let TypeIr::Composite(dim) = self.top_type(&dim_name, node, path)? else {
            return Err(err(
                node,
                path,
                K::BadDimension(format!("{dim_name} is not a composite")),
            ));
        };
        let size_field = |member: &str| {
            let signed = if member == "numInGroup" {
                Signed::WithNonNegativeMin
            } else {
                Signed::No
            };
            size_member(&dim, member, signed)
                .map_err(|m| err(node, path, K::BadDimension(format!("{dim_name}: {m}"))))
        };
        let dimension = DimensionIr {
            block_length: size_field("blockLength")?,
            num_in_group: size_field("numInGroup")?,
            encoded_length: dim.encoded_length,
            type_name: dim_name,
        };
        let block = {
            if self.group_depth >= self.limits.max_depth {
                return Err(self.depth_error(node, path));
            }
            self.group_depth += 1;
            let b = self.block(node, path);
            self.group_depth -= 1;
            let b = b?;
            self.check_leaves(b.leaf_count(), node, path)?;
            if u64::from(b.block_length) > size_max(dimension.block_length) {
                return Err(err(
                    node,
                    path,
                    K::BadDimension(format!(
                        "entry blockLength {} does not fit the {} blockLength of {}",
                        b.block_length, dimension.block_length.primitive, dimension.type_name
                    )),
                ));
            }
            b
        };
        Ok(GroupIr {
            name: name.to_owned(),
            id,
            since_version,
            deprecated: parse_u16(node, "deprecated", path)?,
            semantic_type: attr(node, "semanticType").map(str::to_owned),
            description: attr(node, "description").map(str::to_owned),
            dimension,
            block,
        })
    }

    fn data(&mut self, node: Node, path: &str, name: &str, id: u16) -> Result<DataIr> {
        let since_version = parse_u16(node, "sinceVersion", path)?.unwrap_or(0);
        self.check_since(node, path, since_version)?;
        let type_name = req_attr(node, "type", path)?.trim().to_owned();
        let bad = |m: String| err(node, path, K::BadDataEncoding(format!("{type_name}: {m}")));
        let TypeIr::Composite(enc) = self.top_type(&type_name, node, path)? else {
            return Err(bad("not a composite".into()));
        };
        let length = size_member(&enc, "length", Signed::No).map_err(bad)?;
        let Some(CompositeMember {
            offset: data_offset,
            ty: TypeIr::Encoded(var),
        }) = enc.member("varData")
        else {
            return Err(bad("missing <type name=\"varData\">".into()));
        };
        if var.primitive.size() != 1 {
            return Err(bad("varData must be uint8 or char".into()));
        }
        if *data_offset < length.offset.saturating_add(length.primitive.size()) {
            return Err(bad("varData must follow length".into()));
        }
        let max_length = match enc.member("length").map(|m| &m.ty) {
            Some(TypeIr::Encoded(t)) => t
                .max_value
                .and_then(|v| v.as_i128())
                .and_then(|v| u64::try_from(v).ok()),
            _ => None,
        };
        Ok(DataIr {
            name: name.to_owned(),
            id,
            since_version,
            deprecated: parse_u16(node, "deprecated", path)?,
            semantic_type: attr(node, "semanticType").map(str::to_owned),
            description: attr(node, "description").map(str::to_owned),
            length,
            data_offset: *data_offset,
            max_length,
            character_encoding: var.character_encoding.clone(),
            type_name,
        })
    }

    fn check_since(&self, node: Node, path: &str, since: u16) -> Result<()> {
        if since > self.schema_version {
            return Err(err(
                node,
                path,
                K::SinceVersionAboveSchema {
                    since,
                    schema: self.schema_version,
                },
            ));
        }
        Ok(())
    }
}

fn prim_const(p: Primitive, raw: PrimValue) -> ConstValue {
    match (p, raw) {
        (Primitive::Char, PrimValue::UInt(c)) => ConstValue::Chars(vec![c as u8]),
        _ => ConstValue::Prim(raw),
    }
}

/// A non-constant integer scalar member of a header, dimension or data encoding composite.
/// As sbe-tool (`CompositeType.checkForWellFormed*`), any unsigned width is accepted; a signed
/// type only where sbe-tool accepts it (`numInGroup` with `minValue >= 0`, header ids).
fn size_member(
    c: &CompositeType,
    name: &str,
    signed: Signed,
) -> std::result::Result<SizeField, String> {
    let Some(m) = c.member(name) else {
        return Err(format!("missing member {name:?}"));
    };
    let TypeIr::Encoded(t) = &m.ty else {
        return Err(format!("{name:?} is not a primitive type"));
    };
    if t.length != 1
        || t.constant.is_some()
        || !(t.primitive.is_unsigned_int() || t.primitive.is_signed_int())
    {
        return Err(format!("{name:?} must be a non-constant integer"));
    }
    if t.primitive.is_signed_int() {
        match signed {
            Signed::No => return Err(format!("{name:?} must be unsigned")),
            Signed::WithNonNegativeMin => match t.min_value.and_then(|v| v.as_i128()) {
                Some(min) if min >= 0 => {}
                Some(_) => return Err(format!("{name:?} minValue must be >= 0")),
                None => return Err(format!("signed {name:?} needs a minValue")),
            },
            Signed::Yes => {}
        }
    }
    Ok(SizeField {
        offset: m.offset,
        primitive: t.primitive,
    })
}

/// Largest value a size field can carry (signed fields: non-negative half).
fn size_max(f: SizeField) -> u64 {
    if f.primitive.is_signed_int() {
        f.primitive.mask() >> 1
    } else {
        f.primitive.mask()
    }
}

#[derive(Clone, Copy)]
enum Signed {
    No,
    WithNonNegativeMin,
    Yes,
}

/// sbe-tool (`CompositeType.checkForWellFormedMessageHeader`) requires an unsigned
/// `blockLength` and only warns on the other members' types.
fn header_layout(h: &CompositeType) -> std::result::Result<HeaderLayout, String> {
    Ok(HeaderLayout {
        size: h.encoded_length,
        block_length: size_member(h, "blockLength", Signed::No)?,
        template_id: size_member(h, "templateId", Signed::Yes)?,
        schema_id: size_member(h, "schemaId", Signed::Yes)?,
        version: size_member(h, "version", Signed::Yes)?,
    })
}

fn err(node: Node, path: &str, kind: K) -> SbeIrError {
    let p = node.document().text_pos_at(node.range().start);
    SbeIrError {
        kind,
        path: path.to_owned(),
        pos: Some((p.row, p.col)),
    }
}

fn invalid(attr: &'static str, value: &str, reason: &str) -> K {
    K::InvalidAttribute {
        attr,
        value: value.to_owned(),
        reason: reason.to_owned(),
    }
}

fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attribute(name)
}

fn req_attr<'a>(node: Node<'a, '_>, name: &'static str, path: &str) -> Result<&'a str> {
    attr(node, name).ok_or_else(|| err(node, path, K::MissingAttribute(name)))
}

fn parse_u16(node: Node, name: &'static str, path: &str) -> Result<Option<u16>> {
    attr(node, name)
        .map(|v| {
            v.trim()
                .parse::<u16>()
                .map_err(|e| err(node, path, invalid(name, v, &e.to_string())))
        })
        .transpose()
}

fn parse_u32(node: Node, name: &'static str, path: &str) -> Result<Option<u32>> {
    attr(node, name)
        .map(|v| {
            v.trim()
                .parse::<u32>()
                .map_err(|e| err(node, path, invalid(name, v, &e.to_string())))
        })
        .transpose()
}
