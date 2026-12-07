use super::Result;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Options<'a> {
    pub positional: Vec<&'a str>,
    values: BTreeMap<&'a str, &'a str>,
    multi_values: BTreeMap<&'a str, Vec<&'a str>>,
    flags: BTreeSet<&'a str>,
}

impl<'a> Options<'a> {
    pub(super) fn parse(
        raw: &'a [String],
        flags: &[&str],
        values: &[&str],
        max_positional: usize,
    ) -> Result<Self> {
        Self::parse_with_multi(raw, flags, values, &[], max_positional)
    }

    pub(super) fn parse_with_multi(
        raw: &'a [String],
        flags: &[&str],
        values: &[&str],
        multi_values: &[&str],
        max_positional: usize,
    ) -> Result<Self> {
        let mut result = Self::default();
        let mut args = raw.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if let Some(option) = arg.strip_prefix("--") {
                if flags.contains(&option) {
                    if !result.flags.insert(option) {
                        return Err(format!("duplicate --{option}").into());
                    }
                } else if values.contains(&option) {
                    let value = args
                        .next()
                        .filter(|word| !word.starts_with("--"))
                        .ok_or_else(|| format!("--{option} needs a value"))?;
                    if result.values.insert(option, value).is_some() {
                        return Err(format!("duplicate --{option}").into());
                    }
                } else if multi_values.contains(&option) {
                    let value = args
                        .next()
                        .filter(|word| !word.starts_with("--"))
                        .ok_or_else(|| format!("--{option} needs a value"))?;
                    result.multi_values.entry(option).or_default().push(value);
                } else {
                    return Err("unknown option. See sace --help".into());
                }
            } else {
                result.positional.push(arg);
                if result.positional.len() > max_positional {
                    return Err("too many positional arguments. See sace --help".into());
                }
            }
        }
        Ok(result)
    }

    pub(super) fn value(&self, name: &str) -> Option<&'a str> {
        self.values.get(name).copied()
    }

    pub(super) fn multi_values(&self, name: &str) -> &[&'a str] {
        self.multi_values.get(name).map_or(&[], Vec::as_slice)
    }

    pub(super) fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }
}
