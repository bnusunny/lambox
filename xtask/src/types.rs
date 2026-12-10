//! Language bindings for the protocol types, generated from the JSON Schemas the Rust types
//! produce (`schema/*.schema.json`), so SDK types are never written by hand.
//!
//! Only the schema features those files use are supported: objects with `properties`,
//! `required` and `default`; `$ref` into `$defs`; string enums written as `enum` or as a
//! `oneOf` of `enum`/`const`; nullable types (`["T", "null"]` and `anyOf: [{$ref}, null]`);
//! arrays; string maps (`additionalProperties`); integers with `minimum`. Anything else is an
//! error, so a new schema feature cannot be silently mistranslated.

use std::collections::BTreeMap;

use serde_json::Value;

/// A field's type.
#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Str,
    Int {
        min: Option<i64>,
    },
    Bool,
    /// A named enum or object, from `$defs` or a top-level schema.
    Named(String),
    List(Box<Ty>),
    Map(Box<Ty>),
    Nullable(Box<Ty>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub ty: Ty,
    pub required: bool,
    /// The schema's `default`, when it has one.
    pub default: Option<Value>,
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Def {
    Enum {
        values: Vec<String>,
        doc: Option<String>,
    },
    Object {
        fields: Vec<Field>,
        doc: Option<String>,
    },
}

fn doc(v: &Value) -> Option<String> {
    v.get("description")
        .and_then(Value::as_str)
        .map(String::from)
}

fn ref_name(v: &Value) -> Option<String> {
    v.get("$ref")?
        .as_str()?
        .strip_prefix("#/$defs/")
        .map(String::from)
}

fn enum_values(v: &Value) -> Option<Vec<String>> {
    if v.get("type").and_then(Value::as_str) != Some("string") && v.get("oneOf").is_none() {
        return None;
    }
    if let Some(list) = v.get("enum").and_then(Value::as_array) {
        return list.iter().map(|s| s.as_str().map(String::from)).collect();
    }
    let arms = v.get("oneOf")?.as_array()?;
    let mut out = Vec::new();
    for arm in arms {
        if let Some(c) = arm.get("const").and_then(Value::as_str) {
            out.push(c.to_string());
            continue;
        }
        for s in arm.get("enum")?.as_array()? {
            out.push(s.as_str()?.to_string());
        }
    }
    Some(out)
}

fn scalar(name: &str, min: Option<i64>) -> Result<Ty, String> {
    match name {
        "string" => Ok(Ty::Str),
        "integer" => Ok(Ty::Int { min }),
        "boolean" => Ok(Ty::Bool),
        other => Err(format!("unsupported type {other:?}")),
    }
}

fn ty_of(v: &Value) -> Result<Ty, String> {
    if let Some(name) = ref_name(v) {
        return Ok(Ty::Named(name));
    }
    if let Some(arms) = v.get("anyOf").and_then(Value::as_array) {
        let not_null: Vec<&Value> = arms
            .iter()
            .filter(|a| a.get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        if arms.len() == 2 && not_null.len() == 1 {
            return Ok(Ty::Nullable(Box::new(ty_of(not_null[0])?)));
        }
        return Err(format!("unsupported anyOf {v}"));
    }
    let min = v.get("minimum").and_then(Value::as_i64);
    match v.get("type") {
        Some(Value::String(t)) if t == "array" => Ok(Ty::List(Box::new(ty_of(
            v.get("items").ok_or("array without items")?,
        )?))),
        Some(Value::String(t)) if t == "object" => match v.get("additionalProperties") {
            Some(inner) if inner.is_object() => Ok(Ty::Map(Box::new(ty_of(inner)?))),
            _ => Err(format!("unsupported inline object {v}")),
        },
        Some(Value::String(t)) => scalar(t, min),
        Some(Value::Array(types)) => {
            let names: Vec<&str> = types
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .collect();
            match (names.as_slice(), types.len()) {
                ([one], 2) => Ok(Ty::Nullable(Box::new(scalar(one, min)?))),
                _ => Err(format!("unsupported type list {types:?}")),
            }
        }
        _ => Err(format!("unsupported schema {v}")),
    }
}

fn def_of(v: &Value) -> Result<Def, String> {
    if let Some(values) = enum_values(v) {
        return Ok(Def::Enum {
            values,
            doc: doc(v),
        });
    }
    if v.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!("unsupported definition {v}"));
    }
    let required: Vec<&str> = v
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields = Vec::new();
    if let Some(props) = v.get("properties").and_then(Value::as_object) {
        for (name, p) in props {
            fields.push(Field {
                name: name.clone(),
                ty: ty_of(p).map_err(|e| format!("{name}: {e}"))?,
                required: required.contains(&name.as_str()),
                default: p.get("default").cloned(),
                doc: doc(p),
            });
        }
    }
    Ok(Def::Object {
        fields,
        doc: doc(v),
    })
}

/// Every type in `schemas` (name, schema text), top-level and `$defs`, by name. A name
/// defined twice must be defined the same way.
pub fn collect(schemas: &[(&str, String)]) -> Result<BTreeMap<String, Def>, String> {
    let mut defs: BTreeMap<String, Def> = BTreeMap::new();
    let mut add = |name: &str, def: Def| -> Result<(), String> {
        match defs.get(name) {
            Some(existing) if *existing != def => {
                Err(format!("{name} is defined differently in two schemas"))
            }
            _ => {
                defs.insert(name.to_string(), def);
                Ok(())
            }
        }
    };
    for (name, text) in schemas {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("{name}: {e}"))?;
        if let Some(inner) = v.get("$defs").and_then(Value::as_object) {
            for (dname, d) in inner {
                add(
                    dname,
                    def_of(d).map_err(|e| format!("{name}/{dname}: {e}"))?,
                )?;
            }
        }
        add(name, def_of(&v).map_err(|e| format!("{name}: {e}"))?)?;
    }
    Ok(defs)
}

// ------------------------------------------------------------------------------- python

fn py_member(value: &str) -> String {
    let mut s: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    s
}

fn py_annotation(ty: &Ty) -> String {
    match ty {
        Ty::Str => "str".into(),
        Ty::Int { .. } => "int".into(),
        Ty::Bool => "bool".into(),
        Ty::Named(n) => format!("\"{n}\""),
        Ty::List(t) => format!("List[{}]", py_annotation(t)),
        Ty::Map(t) => format!("Dict[str, {}]", py_annotation(t)),
        Ty::Nullable(t) => format!("Optional[{}]", py_annotation(t)),
    }
}

/// The runtime spec `_model` decodes and encodes with.
fn py_spec(ty: &Ty) -> String {
    match ty {
        Ty::Str => "_STR".into(),
        Ty::Int { min: Some(m) } => format!("(\"int\", {m})"),
        Ty::Int { min: None } => "(\"int\", None)".into(),
        Ty::Bool => "_BOOL".into(),
        Ty::Named(n) => format!("(\"named\", \"{n}\")"),
        Ty::List(t) => format!("(\"list\", {})", py_spec(t)),
        Ty::Map(t) => format!("(\"map\", {})", py_spec(t)),
        Ty::Nullable(t) => format!("(\"nullable\", {})", py_spec(t)),
    }
}

fn py_literal(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("{s:?}"),
        other => format!("{other}"),
    }
}

fn py_doc(text: &Option<String>, indent: &str) -> String {
    match text {
        Some(t) => {
            let body = t.replace('\\', "\\\\").replace("\"\"\"", "'''");
            let lines: Vec<String> = body
                .lines()
                .map(|l| {
                    if l.is_empty() {
                        String::new()
                    } else {
                        format!("{indent}{l}")
                    }
                })
                .collect();
            format!("{indent}\"\"\"{}\"\"\"\n", lines.join("\n").trim_start())
        }
        None => String::new(),
    }
}

/// The Python module for `defs`.
pub fn python(defs: &BTreeMap<String, Def>) -> Result<String, String> {
    let mut out = String::new();
    out.push_str("# Generated by `cargo xtask types` from schema/*.schema.json. Do not edit.\n");
    out.push_str("\"\"\"Protocol types of the lmv-init daemon API.\"\"\"\n\n");
    out.push_str("from __future__ import annotations\n\nimport enum\nfrom dataclasses import dataclass, field\nfrom typing import Dict, List, Optional\n\n");
    out.push_str("from ._model import _BOOL, _STR, Model\n\n__all__ = [\n");
    for name in defs.keys() {
        out.push_str(&format!("    \"{name}\",\n"));
    }
    out.push_str("]\n");
    for (name, def) in defs {
        out.push_str("\n\n");
        match def {
            Def::Enum { values, doc } => {
                out.push_str(&format!("class {name}(str, enum.Enum):\n"));
                out.push_str(&py_doc(doc, "    "));
                for v in values {
                    out.push_str(&format!("    {} = {v:?}\n", py_member(v)));
                }
            }
            Def::Object { fields, doc } => {
                out.push_str(&format!("@dataclass\nclass {name}(Model):\n"));
                out.push_str(&py_doc(doc, "    "));
                // Required fields first: dataclass fields without defaults must come first.
                let mut ordered: Vec<&Field> = fields.iter().filter(|f| f.required).collect();
                ordered.extend(fields.iter().filter(|f| !f.required));
                for f in &ordered {
                    let annotation = py_annotation(&f.ty);
                    let default = if f.required {
                        String::new()
                    } else {
                        match (&f.default, &f.ty) {
                            (Some(Value::Array(a)), _) if a.is_empty() => {
                                " = field(default_factory=list)".into()
                            }
                            (Some(Value::Object(o)), _) if o.is_empty() => {
                                " = field(default_factory=dict)".into()
                            }
                            (Some(v), _) => format!(" = {}", py_literal(v)),
                            (None, Ty::Nullable(_)) => " = None".into(),
                            (None, Ty::List(_)) => " = field(default_factory=list)".into(),
                            (None, Ty::Map(_)) => " = field(default_factory=dict)".into(),
                            (None, _) => {
                                return Err(format!(
                                    "{name}.{}: optional without a default",
                                    f.name
                                ));
                            }
                        }
                    };
                    let annotation = if f.required
                        || matches!(f.ty, Ty::Nullable(_))
                        || f.default.is_some()
                        || matches!(f.ty, Ty::List(_) | Ty::Map(_))
                    {
                        annotation
                    } else {
                        format!("Optional[{annotation}]")
                    };
                    out.push_str(&format!("    {}: {annotation}{default}\n", f.name));
                    if let Some(d) = &f.doc {
                        let one_line = d.lines().map(str::trim).collect::<Vec<_>>().join(" ");
                        out.push_str(&format!(
                            "    \"\"\"{}\"\"\"\n",
                            one_line.replace("\"\"\"", "'''")
                        ));
                    }
                }
                out.push_str("\n    _FIELDS = (\n");
                for f in &ordered {
                    let skip_none = matches!(f.ty, Ty::Nullable(_)) && !f.required;
                    out.push_str(&format!(
                        "        ({:?}, {}, {}, {}),\n",
                        f.name,
                        py_spec(&f.ty),
                        if f.required { "True" } else { "False" },
                        if skip_none { "True" } else { "False" }
                    ));
                }
                out.push_str("    )\n");
            }
        }
    }
    out.push_str("\n\nModel._register(globals())\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_refs_lists_maps_and_enums_are_read() {
        let schema = r##"{"title":"T","type":"object","required":["a"],"properties":{
            "a":{"type":"string"},
            "b":{"type":["integer","null"],"minimum":0},
            "c":{"anyOf":[{"$ref":"#/$defs/E"},{"type":"null"}]},
            "d":{"type":"array","items":{"type":"string"},"default":[]},
            "e":{"type":"object","additionalProperties":{"type":"string"},"default":{}},
            "f":{"type":"boolean","default":false}},
            "$defs":{"E":{"oneOf":[{"type":"string","enum":["x","y"]},{"type":"string","const":"Z_1"}]}}}"##;
        let defs = collect(&[("T", schema.to_string())]).unwrap();
        assert_eq!(
            defs["E"],
            Def::Enum {
                values: vec!["x".into(), "y".into(), "Z_1".into()],
                doc: None
            }
        );
        let Def::Object { fields, .. } = &defs["T"] else {
            panic!()
        };
        let ty = |n: &str| fields.iter().find(|f| f.name == n).unwrap().ty.clone();
        assert_eq!(ty("b"), Ty::Nullable(Box::new(Ty::Int { min: Some(0) })));
        assert_eq!(ty("c"), Ty::Nullable(Box::new(Ty::Named("E".into()))));
        assert_eq!(ty("d"), Ty::List(Box::new(Ty::Str)));
        assert_eq!(ty("e"), Ty::Map(Box::new(Ty::Str)));
        let py = python(&defs).unwrap();
        assert!(py.contains("class E(str, enum.Enum):"));
        assert!(py.contains("    Z_1 = \"Z_1\""));
        assert!(py.contains("    a: str\n"));
        assert!(py.contains("    d: List[str] = field(default_factory=list)"));
        assert!(py.contains("(\"b\", (\"nullable\", (\"int\", 0)), False, True)"));
    }

    #[test]
    fn unsupported_schema_features_are_errors() {
        let schema = r#"{"title":"T","type":"object","properties":{"a":{"type":"number"}}}"#;
        assert!(collect(&[("T", schema.to_string())]).is_err());
        let two = r#"{"title":"T","type":"object","properties":{"a":{"anyOf":[{"type":"string"},{"type":"integer"}]}}}"#;
        assert!(collect(&[("T", two.to_string())]).is_err());
    }
}
