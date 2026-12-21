//! APK resource decoding. The resource table stays available for resolving
//! app-specific XML attributes, references and configuration-dependent values.
use super::{archive::Apk, invalid};
use crate::{decompiler::validate_class_name, DecompileOptions, Result};
pub use asc_arsc::ResTable;
use std::{fmt::Write, path::Path};

// Obfuscators can replace attribute names with strings such as `9c`.
// Qualify invalid names by resource ID so different attributes stay distinct.
struct XmlNames<'a>(&'a ResTable);
impl asc_axml::Resolver for XmlNames<'_> {
    fn reference(&self, id: u32) -> Option<String> {
        self.0.reference(id)
    }
    fn attr_name(&self, id: u32) -> Option<String> {
        let name = asc_axml::Resolver::attr_name(self.0, id)?;
        let mut chars = name.chars();
        if chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            Some(name)
        } else {
            Some(format!("attr_0x{id:08x}"))
        }
    }
}
pub fn decode_xml(bytes: &[u8], table: Option<&ResTable>) -> Result<String> {
    if let Ok(xml) = std::str::from_utf8(bytes) {
        if xml
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with('<')
        {
            return Ok(xml.into());
        }
    }
    let names = table.map(XmlNames);
    Ok(asc_axml::decode_with(
        bytes,
        names.as_ref().map(|t| t as &dyn asc_axml::Resolver),
    )?)
}

pub struct AndroidResources {
    archive: Apk,
    pub table: Option<ResTable>,
}

impl AndroidResources {
    pub fn open(path: impl AsRef<Path>, options: &DecompileOptions) -> Result<Self> {
        let mut archive = Apk::open(path.as_ref(), options)?;
        let has_table = archive.names().any(|n| n == "resources.arsc");
        let table = if has_table {
            Some(ResTable::parse(archive.read("resources.arsc")?)?)
        } else {
            None
        };
        Ok(Self { archive, table })
    }
    pub fn xml(&mut self, name: &str) -> Result<String> {
        decode_xml(&self.archive.read(name)?, self.table.as_ref())
    }
    pub fn manifest(&mut self) -> Result<String> {
        self.xml("AndroidManifest.xml")
    }

    /// Emit decoded XML files and a tab-separated inventory of all resource
    /// configurations. The output directory is controlled by the caller.
    pub fn emit(&mut self, mut emit: impl FnMut(&str, &str) -> Result<()>) -> Result<()> {
        // The resource table is authoritative even if a packager renamed res/.
        let mut referenced = std::collections::HashSet::new();
        if let Some(table) = &self.table {
            table.for_each_string(|_, _, path| {
                if path.ends_with(".xml") && path.contains('/') {
                    referenced.insert(path.to_owned());
                }
            });
        }
        let mut names = self
            .archive
            .names()
            .filter(|n| {
                *n == "AndroidManifest.xml"
                    || (n.starts_with("res/") && n.ends_with(".xml"))
                    || referenced.contains(*n)
            })
            .map(String::from)
            .collect::<Vec<_>>();
        names.sort_unstable();
        if names.is_empty() && self.table.is_none() {
            return Err(invalid("no Android resources in archive"));
        }
        for name in names {
            validate_class_name(&name)?;
            emit(&name, &self.xml(&name)?)?;
        }
        if let Some(table) = &self.table {
            let mut out = String::from("id\tname\tconfiguration\tvalue\n");
            for id in table.ids() {
                let name = table.ref_name(id);
                for entry in table.values(id) {
                    let value = table.format_entry(id, &entry.value);
                    let value = value
                        .replace('\t', "\\t")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r");
                    writeln!(&mut out, "{id:#010x}\t{name}\t{}\t{value}", entry.config).unwrap();
                }
            }
            emit("resources.tsv", &out)?;
        }
        Ok(())
    }
}
