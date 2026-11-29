use std::{collections::HashMap, env, io, path::Path};

use toml::Value;

pub(super) fn resolve(value: &mut Value, config: &Path) -> Result<(), String> {
    let mut environment = Environment {
        config,
        dotenv: None,
    };
    environment.expand_toml(value)
}

struct Environment<'a> {
    config: &'a Path,
    dotenv: Option<HashMap<String, String>>,
}

impl Environment<'_> {
    fn expand_toml(&mut self, value: &mut Value) -> Result<(), String> {
        match value {
            Value::String(text) => self.expand(text),
            Value::Array(values) => values
                .iter_mut()
                .try_for_each(|value| self.expand_toml(value)),
            Value::Table(table) => {
                let webhook = table.get("type").and_then(Value::as_str) == Some("webhook");
                for (key, value) in table {
                    if webhook && key == "json" {
                        if let Some(template) = value.as_str().filter(|text| text.contains("${")) {
                            let mut payload = serde_json::from_str(template)
                                .map_err(|err| format!("invalid webhook JSON: {err}"))?;
                            self.expand_json(&mut payload)?;
                            *value = Value::String(payload.to_string());
                        }
                    } else {
                        self.expand_toml(value)?;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn expand_json(&mut self, value: &mut serde_json::Value) -> Result<(), String> {
        match value {
            serde_json::Value::String(text) => self.expand(text),
            serde_json::Value::Array(values) => values
                .iter_mut()
                .try_for_each(|value| self.expand_json(value)),
            serde_json::Value::Object(fields) => fields
                .values_mut()
                .try_for_each(|value| self.expand_json(value)),
            _ => Ok(()),
        }
    }

    fn expand(&mut self, text: &mut String) -> Result<(), String> {
        if !text.contains("${") {
            return Ok(());
        }
        let mut result = String::new();
        let mut rest = text.as_str();
        while let Some((prefix, placeholder)) = rest.split_once("${") {
            result.push_str(prefix);
            let (name, suffix) = placeholder
                .split_once('}')
                .ok_or("unterminated environment variable reference")?;
            if !name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
                || !name
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
            {
                return Err("invalid environment variable name in reference".into());
            }
            result.push_str(&self.get(name)?);
            rest = suffix;
        }
        result.push_str(rest);
        *text = result;
        Ok(())
    }

    fn get(&mut self, name: &str) -> Result<String, String> {
        match env::var(name) {
            Ok(value) => return Ok(value),
            Err(env::VarError::NotUnicode(_)) => {
                return Err(format!("environment variable {name} is not UTF-8"));
            }
            Err(env::VarError::NotPresent) => {}
        }
        if self.dotenv.is_none() {
            let path = self.config.with_file_name(".env");
            let values = match dotenvy::from_path_iter(&path) {
                Ok(entries) => entries
                    .collect::<Result<HashMap<_, _>, _>>()
                    .map_err(|_| format!("could not parse {}", path.display()))?,
                Err(dotenvy::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                    HashMap::new()
                }
                Err(_) => return Err(format!("could not read {}", path.display())),
            };
            self.dotenv = Some(values);
        }
        self.dotenv
            .as_ref()
            .and_then(|values| values.get(name))
            .cloned()
            .ok_or_else(|| format!("environment variable {name} is not set"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_config_local_variables_without_breaking_json() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        std::fs::write(
            directory.path().join(".env"),
            "FACADE_TEST_KEY=abc\nFACADE_TEST_MESSAGE='a \"quoted\" value'\n",
        )
        .unwrap();
        let mut values = toml::from_str(
            r#"type = "webhook"
url = "https://example.test/?key=${FACADE_TEST_KEY}"
header = { Authorization = "Bearer ${FACADE_TEST_KEY}" }
json = '{"message":"${FACADE_TEST_MESSAGE} {file_path}","values":["${FACADE_TEST_KEY}"]}'
"#,
        )
        .unwrap();
        resolve(&mut values, &config).unwrap();
        assert_eq!(
            values["url"].as_str(),
            Some("https://example.test/?key=abc")
        );
        assert_eq!(
            values["header"]["Authorization"].as_str(),
            Some("Bearer abc")
        );
        let payload: serde_json::Value =
            serde_json::from_str(values["json"].as_str().unwrap()).unwrap();
        assert_eq!(payload["message"], "a \"quoted\" value {file_path}");
        assert_eq!(payload["values"][0], "abc");
    }

    #[test]
    fn reports_missing_variables() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let mut value = Value::String("${FACADE_TEST_UNSET_KEY}".into());
        assert_eq!(
            resolve(&mut value, &config).unwrap_err(),
            "environment variable FACADE_TEST_UNSET_KEY is not set"
        );
    }
}
