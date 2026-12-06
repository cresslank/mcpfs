mod help;

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};

use crate::MAX_TOOL_INPUT;

// Use literal shell words for paths and case patterns, including quotes.
pub(crate) fn shell_word(script: &mut Vec<u8>, bytes: &[u8]) {
    script.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.push(b'\'');
}

/// Absolute paths that generated tool and search scripts run.
#[derive(Clone, Debug)]
pub struct ScriptPaths {
    /// The mcpfs helper that encodes arguments and calls the mounted tool.
    pub helper: PathBuf,
    /// The Bash interpreter named on each script's shebang line.
    pub bash: PathBuf,
}

const DEFAULT_BASH: &str = "/bin/bash";
// Linux reads at most this many bytes of a script's first line.
const SHEBANG_LIMIT: usize = 256;

impl ScriptPaths {
    /// Resolve executable local paths once, independently of the caller's `PATH`.
    pub fn local(helper: PathBuf) -> Result<Self> {
        ensure!(
            helper.is_absolute() && executable_file(&helper),
            "mcpfs helper is not an executable regular file: {}",
            helper.display()
        );
        let bash = local_bash(Path::new(DEFAULT_BASH), std::env::var_os("PATH").as_deref())?;
        Ok(Self { helper, bash })
    }

    /// Scripts for another system, such as a virtio-fs guest, run /bin/bash.
    pub fn guest(helper: PathBuf) -> Self {
        Self {
            helper,
            bash: DEFAULT_BASH.into(),
        }
    }

    pub(crate) fn shebang(&self) -> Vec<u8> {
        let mut line = b"#!".to_vec();
        line.extend_from_slice(self.bash.as_os_str().as_encoded_bytes());
        line.push(b'\n');
        line
    }
}

fn local_bash(default: &Path, search: Option<&OsStr>) -> Result<PathBuf> {
    if usable_interpreter(default) {
        return Ok(default.into());
    }
    search
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("bash"))
        .find(|bash| usable_interpreter(bash))
        .with_context(|| {
            format!(
                "no executable Bash interpreter: {} is unusable and PATH has no usable absolute bash",
                default.display()
            )
        })
}

fn usable_interpreter(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    // The kernel splits the shebang line at whitespace and does not unquote it.
    path.is_absolute()
        && 3 + bytes.len() <= SHEBANG_LIMIT
        && bytes.iter().all(u8::is_ascii_graphic)
        && executable_file(path)
}

pub(crate) fn executable_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file())
        && CString::new(path.as_os_str().as_encoded_bytes()).is_ok_and(|path| {
            // SAFETY: the path is a valid NUL-terminated string for the call.
            let result = unsafe {
                libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS)
            };
            result == 0
        })
}

const HELP_LIMIT: usize = 64 * 1024;
const OPTION_LIMIT: usize = 64 * 1024;

/// Return the encoded shell-word length when it fits in the supplied space.
pub(crate) fn quoted_len(bytes: &[u8], limit: usize) -> Option<usize> {
    if bytes.len() > limit {
        return None;
    }
    let size = 2 + bytes.len() + 3 * bytes.iter().filter(|&&b| b == b'\'').count();
    (size <= limit).then_some(size)
}

fn option_table(fields: &BTreeMap<&str, String>, fallback: &str, limit: usize) -> Option<Vec<u8>> {
    let mut table = Vec::new();
    for (&key, hint) in fields {
        if !is_option_name(key) || hint == fallback {
            continue;
        }
        let remaining = limit - table.len();
        let size = quoted_len(key.as_bytes(), remaining)?
            + b") value_type=".len()
            + quoted_len(hint.as_bytes(), remaining)?
            + b" ;;\n".len();
        if size > remaining {
            return None;
        }
        shell_word(&mut table, key.as_bytes());
        table.extend_from_slice(b") value_type=");
        shell_word(&mut table, hint.as_bytes());
        table.extend_from_slice(b" ;;\n");
    }
    let remaining = limit - table.len();
    let declared = if fallback == "forbidden" {
        fields
            .keys()
            .filter(|name| is_option_name(name))
            .map(|name| format!("--{}", help::visible(name)))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        String::new()
    };
    let diagnostic = b" declared_options=";
    let fallback_size =
        b"*) value_type=".len() + quoted_len(fallback.as_bytes(), remaining)? + b" ;;\n".len();
    if fallback_size
        + if declared.is_empty() {
            0
        } else {
            diagnostic.len() + quoted_len(declared.as_bytes(), remaining)?
        }
        > remaining
    {
        return None;
    }
    table.extend_from_slice(b"*) value_type=");
    shell_word(&mut table, fallback.as_bytes());
    if !declared.is_empty() {
        table.extend_from_slice(diagnostic);
        shell_word(&mut table, declared.as_bytes());
    }
    table.extend_from_slice(b" ;;\n");
    Some(table)
}

fn required_names(input: &Value) -> Option<Vec<u8>> {
    if input["type"] != "object"
        || [
            "allOf",
            "anyOf",
            "oneOf",
            "$ref",
            "$dynamicRef",
            "$recursiveRef",
        ]
        .iter()
        .any(|key| input.get(key).is_some())
    {
        return Some(Vec::new());
    }
    let Some(required) = input.get("required") else {
        return Some(Vec::new());
    };
    let names = required.as_array()?;
    if names.is_empty() {
        return Some(Vec::new());
    }
    let mut remaining = OPTION_LIMIT;
    for name in names {
        remaining = remaining.checked_sub(name.as_str()?.len() + 3)?;
    }
    let json = serde_json::to_vec(required).ok()?;
    quoted_len(&json, OPTION_LIMIT)?;
    Some(json)
}

pub(crate) fn script(paths: &ScriptPaths, name: &str, desc: &Value) -> Vec<u8> {
    script_with_limits(paths, name, desc, HELP_LIMIT, OPTION_LIMIT)
}

fn script_with_limits(
    paths: &ScriptPaths,
    name: &str,
    desc: &Value,
    help_limit: usize,
    option_limit: usize,
) -> Vec<u8> {
    let input = &desc["inputSchema"];
    let options = help::option_types(input, option_limit);
    let table = options
        .as_ref()
        .and_then(|options| option_table(&options.fields, &options.fallback, option_limit));
    let mut out = paths.shebang();
    help::write_header(
        &mut out,
        name,
        desc,
        options.as_ref().filter(|_| table.is_some()),
        help_limit,
    );
    out.extend_from_slice(b"\n# --- Executable logic ---\ndriver=");
    shell_word(&mut out, paths.helper.as_os_str().as_encoded_bytes());
    out.extend_from_slice(b"\nrequired_names=");
    let required = required_names(input);
    shell_word(&mut out, required.as_deref().unwrap_or(b"!"));
    out.extend_from_slice(b"\nset_value_type() {\n  case \"$1\" in\n");
    out.extend_from_slice(
        table
            .as_deref()
            .unwrap_or(b"*) value_type='json-only' ;;\n"),
    );
    out.extend_from_slice(b"  esac\n}\n");
    out.extend_from_slice(include_bytes!("tool.sh"));
    out
}

fn is_option_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

// Decode each value separately so even quotes, newlines and commas are always data.
fn option_value(name: &str, hint: &str, text: &str) -> Result<Value> {
    if hint == "string" {
        return Ok(Value::String(text.into()));
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let kind = help::json_type(&value);
        if hint == "auto"
            || hint.split('|').any(|allowed| {
                allowed == kind
                    || (allowed == "number" && value.is_number())
                    || (allowed == "integer" && value.as_f64().is_some_and(|n| n.fract() == 0.0))
            })
        {
            return Ok(value);
        }
    }
    if hint == "auto" || hint.split('|').any(|kind| kind == "string") {
        return Ok(Value::String(text.into()));
    }
    bail!(
        "--{name} expects a JSON value of type {}",
        hint.replace('|', " or ")
    )
}

fn named_input(fields: &[OsString]) -> Result<Map<String, Value>> {
    let (fields, remainder) = fields.as_chunks::<3>();
    ensure!(
        remainder.is_empty() && !fields.is_empty(),
        "invalid named arguments"
    );
    let mut object = Map::new();
    for [name, hint, value] in fields {
        let name = name.to_str().context("option name must be UTF-8")?;
        let hint = hint.to_str().context("invalid option type")?;
        let value = value.to_str().context("option value must be UTF-8")?;
        ensure!(!object.contains_key(name), "duplicate option --{name}");
        object.insert(name.into(), option_value(name, hint, value)?);
    }
    Ok(object)
}

pub fn input(args: &[OsString]) -> Result<Vec<u8>> {
    parse_input(args, io::stdin().lock())
}

fn parse_input(args: &[OsString], stdin: impl Read) -> Result<Vec<u8>> {
    let (required, args) = match args {
        [flag, names, args @ ..] if flag == "--required" => (
            serde_json::from_slice::<Vec<String>>(names.as_encoded_bytes())
                .context("invalid required argument names")?,
            args,
        ),
        _ => (Vec::new(), args),
    };
    let check_required = |object: &Map<String, Value>| {
        let missing: Vec<_> = required
            .iter()
            .filter(|name| !object.contains_key(*name))
            .map(|name| format!("{name:?}"))
            .collect();
        ensure!(
            missing.is_empty(),
            "missing required arguments: {}",
            missing.join(", ")
        );
        Ok(())
    };
    ensure!(
        !args.is_empty(),
        "pass {{}} for a call without arguments, --name VALUE options, a JSON object, or - to read JSON from stdin"
    );
    if let [mode, fields @ ..] = args
        && mode == "--fields"
    {
        let object = named_input(fields)?;
        check_required(&object)?;
        let bytes = serde_json::to_vec(&object)?;
        ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
        return Ok(bytes);
    }
    let read_stdin = matches!(args, [arg] if arg == "-");
    let bytes = if read_stdin {
        let mut bytes = Vec::new();
        stdin
            .take(MAX_TOOL_INPUT as u64 + 1)
            .read_to_end(&mut bytes)?;
        bytes
    } else {
        let [arg] = args else {
            bail!("expected one JSON object or - for stdin")
        };
        arg.as_encoded_bytes().to_vec()
    };
    ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
    if read_stdin && bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("expected a JSON object on stdin; use {{}} for a call with no arguments");
    }
    let object = serde_json::from_slice::<Map<String, Value>>(&bytes).context(if read_stdin {
        "expected a JSON object on stdin"
    } else {
        "expected a JSON object"
    })?;
    check_required(&object)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
