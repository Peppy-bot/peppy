//! A file's typed argument values. Resolve them before the composer caches
//! fragments or applies overrides, while every reference still belongs to
//! exactly one document.

use super::composition::{Adjustment, ArgumentOverrides, ComponentAxis, OptionDeployment};
use super::types::Deployment;
use config::{AnyType, runtime::Name};
use serde::{
    Deserialize,
    de::{self, Deserializer, MapAccess, Visitor},
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct ArgumentVariables(BTreeMap<Name, AnyType>);

fn contains_reference(value: &AnyType) -> bool {
    match value {
        AnyType::Object(fields) => {
            fields.contains_key("$var") || fields.values().any(contains_reference)
        }
        AnyType::Array(items) => items.iter().any(contains_reference),
        _ => false,
    }
}

impl<'de> Deserialize<'de> for ArgumentVariables {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Declarations;

        impl<'de> Visitor<'de> for Declarations {
            type Value = ArgumentVariables;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of variable names to literal argument values")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<Name, AnyType>()? {
                    if contains_reference(&value) {
                        return Err(de::Error::custom(format!(
                            "variable `{name}` must hold a literal value. Use `$var` as the whole argument value"
                        )));
                    }
                    if !value.has_only_finite_numbers() {
                        return Err(de::Error::custom(format!(
                            "variable `{name}` contains a non-finite number. Use finite JSON5 numbers"
                        )));
                    }
                    if values.insert(name.clone(), value).is_some() {
                        return Err(de::Error::custom(format!(
                            "duplicate variable `{name}`. Declare it once in `variables`"
                        )));
                    }
                }
                Ok(ArgumentVariables(values))
            }
        }

        deserializer.deserialize_map(Declarations)
    }
}

impl ArgumentVariables {
    /// Inline options belong to this file. An option's file paths are read
    /// separately, each with its own declarations.
    pub(super) fn resolve(
        &self,
        nodes: &mut [Deployment],
        options: &mut [OptionDeployment],
        components: &mut [ComponentAxis],
        adjustments: &mut [Adjustment],
    ) -> Result<(), String> {
        for instance in nodes.iter_mut().flat_map(|node| &mut node.instances) {
            self.arguments(instance.instance_id.as_str(), &mut instance.arguments)?;
        }
        for entry in options {
            self.overrides(&mut entry.arguments, &mut entry.adjustments)?;
            for copy in &mut entry.instances {
                self.overrides(&mut copy.arguments, &mut copy.adjustments)?;
            }
        }
        for option in components
            .iter_mut()
            .flat_map(|axis| axis.options.values_mut())
        {
            if let Some(body) = &mut option.body {
                self.resolve(
                    &mut body.deployments,
                    &mut body.option_deployments,
                    &mut body.components,
                    &mut body.adjustments,
                )?;
            }
            self.adjustments(&mut option.adjustments)?;
        }
        self.adjustments(adjustments)
    }

    fn overrides(
        &self,
        overrides: &mut ArgumentOverrides,
        adjustments: &mut [Adjustment],
    ) -> Result<(), String> {
        for (target, arguments) in overrides {
            self.arguments(target, arguments)?;
        }
        self.adjustments(adjustments)
    }

    fn adjustments(&self, adjustments: &mut [Adjustment]) -> Result<(), String> {
        for adjustment in adjustments {
            if let Some(arguments) = &mut adjustment.set_arguments {
                self.arguments(adjustment.target.as_str(), arguments)?;
            }
        }
        Ok(())
    }

    fn arguments(
        &self,
        instance: &str,
        arguments: &mut BTreeMap<String, AnyType>,
    ) -> Result<(), String> {
        for (argument, value) in arguments {
            if !contains_reference(value) {
                continue;
            }
            let location = || format!("instance `{instance}` argument `{argument}`");
            let reference = match value {
                AnyType::Object(fields) if fields.len() == 1 => fields.get("$var"),
                _ => None,
            };
            let Some(AnyType::String(name)) = reference else {
                return Err(format!(
                    "{}: use the reference `{{ $var: \"name\" }}` as the whole argument value",
                    location()
                ));
            };
            let name = Name::new(name.as_str()).map_err(|_| {
                format!(
                    "{}: invalid variable name `{name}`. Use a nonempty name with letters, digits, `_` or `-`",
                    location()
                )
            })?;
            let literal = self.0.get(&name).ok_or_else(|| {
                format!(
                    "{}: undefined variable `{name}`. Declare it in `variables` in this file",
                    location()
                )
            })?;
            value.clone_from(literal);
        }
        Ok(())
    }
}
