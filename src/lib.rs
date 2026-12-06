use std::ffi::OsString;
use std::path::Path;

use anyhow::{Result, anyhow};
use mcpfs_ioctl::ToolInputError;

const USAGE: &str = "\
mcpfs invoke TOOL_PATH [--pretty] [--json] [--media-dir DIR] (JSON_OBJECT | -)
mcpfs search SEARCH_SCRIPT [--tools] [--resources] [--skills] QUERY";

/// Run the helper commands used by generated tool and search scripts.
pub fn run_helper(args: &[OsString]) -> Result<u8> {
    match args {
        [op, file, rest @ ..] if op == "invoke" => mcpfs_ioctl::invoke_cli(Path::new(file), rest),
        [op, file, rest @ ..] if op == "search" => {
            mcpfs_vfs::search_script(Path::new(file), rest).map(|found| u8::from(!found))
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => Err(anyhow!("{USAGE}").context(ToolInputError)),
    }
}

/// Report whether the helper rejected local input before attempting any call.
pub fn is_usage_error(error: &anyhow::Error) -> bool {
    error.is::<ToolInputError>()
}
