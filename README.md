# mcpfs

Expose one or more MCP servers as a read-only filesystem. Mount it locally with Linux FUSE or serve it to a Linux guest over vhost-user virtio-fs. Open resource and skill files with normal Unix tools. Run each mounted tool as a shell command with named options or JSON input.

**mcpfs is a developer demo and is not production ready. Only use it with MCP servers you trust.** Mounting a server processes its catalog immediately, before you open a file or run a tool. A slow or faulty server can delay startup for every server on the same mount.

## Build

From the repository root on Linux, build all three binaries with Rust and Cargo. The TLS backend needs a C compiler, `pkg-config`, and OpenSSL development headers.

```sh
cargo build --workspace --locked --release
```

The binaries are `target/release/mcpfs-fusefs` (local mounts), `target/release/mcpfs-virtiofs` (VM backend), and `target/release/mcpfs` (guest helper).

## Examples

To try mcpfs on a FUSE-capable host, run the single-server demo. It mounts the bundled Python fixture, reads a resource and a skill, invokes a tool, and unmounts on exit.

```sh
./examples/fuse-single/run.sh
```

| Adapter | One MCP server | Multiple MCP servers |
| --- | --- | --- |
| FUSE | [fuse-single](examples/fuse-single/README.md) | [fuse-multi](examples/fuse-multi/README.md) |
| QEMU virtio-fs | [qemu-single](examples/qemu-single/README.md) | [qemu-multi](examples/qemu-multi/README.md) |

For the QEMU demos, `MCPFS_QEMU_MEMORY` and `MCPFS_QEMU_CPU` override guest memory and CPU, defaulting to `1G` and `max`.

## Mount with FUSE

Run these commands from the repository root on Linux. For an unprivileged mount, the user needs access to `/dev/fuse` and the FUSE 3 `fusermount3` helper. At startup, mcpfs checks that its helper and chosen Bash interpreter are executable regular files. It prefers `/bin/bash`, then looks for an executable Bash at an absolute, shebang-safe path on the mounting process's `PATH`. The mount fails if neither is usable.

```bash
mkdir -p /tmp/openai-docs
target/release/mcpfs-fusefs mount https://developers.openai.com/mcp /tmp/openai-docs
```

The mount runs in the foreground. In another terminal, read the tool's manual, run a search, and unmount it.

```bash
ls /tmp/openai-docs/tools
/tmp/openai-docs/tools/list_api_endpoints --help
/tmp/openai-docs/tools/list_api_endpoints '{}'
/tmp/openai-docs/tools/search_openai_docs --pretty --query 'Responses API streaming' --limit=1
fusermount3 -u -- /tmp/openai-docs
```

Ctrl-C and SIGTERM unmount the filesystem before closing its MCP sessions, then exit successfully. If an MCP session ends unexpectedly, the daemon unmounts, reports which server disconnected, and exits with an error. A service manager can restart it to rebuild the catalog; mcpfs does not reconnect in place.

This example uses the public documentation server. [OpenAI Docs MCP](https://developers.openai.com/learn/docs-mcp)

| Server | Arguments after `mount` |
| --- | --- |
| Streamable HTTP, including request-scoped SSE | `https://host.example/mcp /tmp/mcp` |
| Local stdio, including authenticated bridges | `stdio:// /tmp/mcp -- program arg1 arg2` |
| Concrete resource from a template or an unlisted URI | `https://host.example/mcp /tmp/mcp --resource 'records://team/42'` |
| Tool calls and resource reads that need more than five seconds | `https://host.example/mcp /tmp/mcp --request-timeout 60` |
| Expose only tools starting with `search_` | `https://host.example/mcp /tmp/mcp --allow-tool 'search_*'` |

For the single-server syntax above, set `MCPFS_BEARER_TOKEN` in the mounting process's environment for a fixed HTTP bearer token. If set, it must be nonempty and contain only printable ASCII characters without spaces; an invalid value prevents the mount. Remount after replacing the token. Stdio launches the supplied argv directly and does not use HTTP bearer tokens.

Use repeatable `--allow-tool PATTERN` and `--deny-tool PATTERN` options to control which tools a server exposes. Patterns match the original tool names, before filesystem encoding. `*` matches any run of characters, including none; every other character is literal. Quote wildcard patterns to keep the shell from expanding them. With an allow list, only matching tools are exposed. Deny matches always win. Each pattern must match at least one advertised tool or the mount fails. The daemon reports how many tools it hid per server. Hidden tools have no file, merged alias, or search result.

Use `--policy-command PATH` to check each call to an exposed tool before mcpfs sends it. Give one absolute path to an executable; wrap any extra arguments in a script. The program receives no arguments and reads one JSON document from stdin, for example:

```json
{"version":1,"server":"docs","tool":"search","arguments":{"query":"streaming"}}
```

`server` is `null` in a single-server mount. Use a trusted program: it must read the entire document itself and exit only after making its decision. Its own exit `0` allows the call. mcpfs kills the program's process group when it exits, times out, or is cancelled, and refuses any call whose input remains unread. It cannot tell which process read bytes before the program exited. Spawn failure, an unsuccessful exit, incomplete input delivery, or a five-second timeout denies the call. mcpfs discards the program's stdout and stderr. A denial sends nothing, leaves cached resources intact, and exits `4` with `outcome: "not_sent"`. The program inherits only `PATH`, `HOME`, `LANG`, and `TZ` when set, excluding any variable configured as a bearer token.

The policy and credential program options require Linux 5.3 or later.

### HTTP authentication

For a rotating token, use `--bearer-token-command PATH` on an HTTP server instead of `MCPFS_BEARER_TOKEN` or `--bearer-token-env`. Give one absolute path to an executable. It takes no arguments, gets no stdin, and inherits only `PATH`, `HOME`, `LANG`, and `TZ` when set, excluding any variable configured as a bearer token. Its stderr is discarded.

Print either a bare token (cached for one minute) or `{"token":"…","expires_in":SECONDS}` with a positive number of seconds no greater than one year. mcpfs caches the JSON token for at most one hour and refreshes a little before the cache expires. If the program takes more than ten seconds, fails, or prints invalid or more than 64 KiB of output, mcpfs does not send the request. A tool call that cannot obtain credentials exits `4` with `outcome: "not_sent"`.

mcpfs kills the credential program's process group on exit, timeout, or cancellation. A queued tool call or resource read cannot start the program, including when its event stream resumes.

An HTTP 401 discards the rejected cached token. mcpfs never replays the failed request; the next request obtains a fresh token. A tool call that received a 401 exits `3` with `outcome: "unknown"`.

Use an `https://` endpoint whenever you supply a bearer token. With `http://`, mcpfs sends the token in the clear.

### Mount multiple servers

```bash
mkdir -p /tmp/mcp
target/release/mcpfs-fusefs mount /tmp/mcp \
  --server docs https://developers.openai.com/mcp \
  --server local stdio:// --command /path/to/mcp-server
```

Repeat `--server NAME URI` to add a server. Put its `--resource URI`, `--bearer-token-env VAR` or `--bearer-token-command PATH`, `--request-timeout SECONDS`, `--allow-tool PATTERN`, `--deny-tool PATTERN`, and `--policy-command PATH` options before `--command`. For stdio, `--command` takes the program and its arguments up to the next `--server`. In a named mount, each HTTP server's bearer credentials must be configured explicitly.

The example exposes `docs/tools/` and the namespaces provided by `local/`. The mount also provides merged `tools/`, `resources/`, and `skills/` directories wherever there are entries. Unique names keep their paths. If two servers both have a tool named `search`, the merged directory exposes `tools/docs:search` and `tools/local:search`. Resources collide at the same relative path. Skill directory collisions receive the prefix on the directory, so each skill keeps its own `SKILL.md` and supporting files. A server named `search`, `tools`, `resources`, or `skills` gets a `~server-` prefix on its top-level directory.

## Serve a virtio-fs share

Install the `mcpfs` binary and Bash at `/bin/bash` inside the Linux guest for executable tool and search scripts. On the host, run the virtio-fs backend with that guest binary's path and a socket in a private runtime directory.

```bash
socket="$XDG_RUNTIME_DIR/mcpfs.sock"
target/release/mcpfs-virtiofs \
  --guest-helper /usr/local/bin/mcpfs --uid 1000 --gid 1000 \
  https://developers.openai.com/mcp "$socket"
```

Pass the socket to a VMM's vhost-user virtio-fs device. For QEMU, these options add the device with the tag `mcpfs` to a VM configured with 2 GiB of RAM. Adjust the guest UID, GID, and memory size to fit your VM.

```text
-object memory-backend-memfd,id=mem,size=2G,share=on
-machine memory-backend=mem
-chardev socket,id=mcpfs,path=/path/to/mcpfs.sock
-device vhost-user-fs-pci,chardev=mcpfs,tag=mcpfs
```

Inside the guest, run `mount -t virtiofs -o ro mcpfs /mnt/mcp`. The backend uses the same single-server and named-server arguments as the FUSE CLI, with a socket path in place of the mountpoint. The guest UID and GID default to the daemon's effective IDs. A process that can execute the mounted tools can act with the backend's MCP credentials. [QEMU vhost-user backends](https://www.qemu.org/docs/master/system/devices/virtio/vhost-user.html)

Each daemon serves one VMM connection with a high-priority queue and a single request queue. Start a new daemon for a new connection. The guest validation used QEMU with shared memory and an externally managed socket.

For a resource whose size is learned on open, guest programs that use `sendfile` can see the initial zero size until the kernel refreshes its attributes. A direct read, such as `dd if=/mnt/mcp/resources/example`, fetches the bytes immediately.

## Crates

- `mcpfs` provides the common tool and search commands and the helper binary for guests.
- `mcpfs-fusefs` adapts the VFS to a local Linux FUSE mount.
- `mcpfs-virtiofs` adapts the VFS to guest filesystem requests on vhost-user queues.
- `mcpfs-vfs` owns MCP sessions, the namespace, resource and skill caches, open file handles, and tool result selection.
- `mcpfs-ioctl` maps the VFS to the Linux tool invocation ABI used by both adapters.

## Files and names

For a server advertising `foo://a/b/c`, a `demo` skill, and a `do_stuff` tool:

```text
search
resources/foo/a/b/c
resources/skill/demo/SKILL.md
skills/demo/SKILL.md
skills/demo/references/guide.txt
tools/do_stuff
```

- **Resources** use cached bytes on open when available. A text response becomes UTF-8, a blob becomes its decoded bytes, and a multipart reply becomes a JSON array preserving the individual content blocks. An open fd keeps a consistent copy across seeks and partial reads. Until a file is opened, its size comes from the listing, or is zero if the server supplied none.
- **Skills** use the [MCP Skills extension](https://skills.extensions.modelcontextprotocol.io/). The driver follows paginated manifests, verifies advertised SHA-256 digests and sizes on open, and enumerates dynamic skills through `resources/directory/read` where available. Listed `skill://` resources are also visible under `skills/`. An extension-declared skill with another URI scheme lives at `skills/~scheme/<scheme>/…`. All skill files are ordinary, non-executable data.
- **Tools** are executable Bash scripts. Open one as text to read its name, description, and schemas in comments above the executable logic. Pass `--help` to print that information.
- **Names** preserve URI scheme, authority, and slash-separated path. Unsafe bytes, a literal percent or tilde, and dot segments use uppercase percent encoding. Empty components use `~empty`. Non-hierarchical URIs use `~opaque`. Query strings and fragments stay on the final component after `~suffix`. If a resource is also a parent (e.g. `foo://a/b` and `foo://a/b/c`), its own bytes live at `resources/foo/a/b/~value`. Overlong components and paths use SHA-256 names. The original URI and tool name are available as xattrs.
- **Discovery** runs once per server and follows pagination. Each of `resources/`, `skills/`, and `tools/` appears when it contains an entry. Remount to refresh names. Repeat `--resource URI` for concrete template instances. Prompts, sampling, interactive elicitation, and interactive OAuth flows have no filesystem mapping.

Discovery reserves space for up to 262,144 projected nodes across all servers in the mount. Each path reserves space for its parent directories and any merged view, so shared prefixes can make the estimate larger than the final inode count. If the catalog exceeds the limit, the mount fails during discovery.

All servers in a mount share a 64 MiB catalog budget. Discovery estimates the size of decoded entries and pagination cursors, and counts filesystem entries, generated tool scripts, and the search index against the same budget. If the catalog exceeds the budget, the mount fails to start. Total process memory can be higher while responses are in flight or temporary data is being built.

### Search the catalog

```bash
/tmp/mcp/search 'streaming'
/tmp/mcp/search --tools 'OpenAPI'
/tmp/mcp/search --resources --skills 'reference'
```

`search` matches a case-insensitive literal substring against names, advertised descriptions, and original resource URIs. It prints one path relative to the mount root per match. Scope flags can be combined, and the default searches all three namespaces. On a multi-server mount it prints paths from the merged views. Skills resolve to their `SKILL.md` files. Search reads the catalog snapshot locally, so it can run without making an MCP request. An empty result succeeds with no output.

### Tool arguments

Each tool's embedded help is limited to 64 KiB. If detailed help exceeds the limit, `--help` shows a short usage message. Named options have a separate limit. If their table is too large, pass a JSON object as an argument or pass `-` to read it from stdin.

These three commands send the same input to the search tool.

```bash
tool=/tmp/openai-docs/tools/search_openai_docs
"$tool" --query 'Responses API streaming' --limit=1
printf '%s\n' '{"query":"Responses API streaming","limit":1}' | "$tool" -
"$tool" '{"query":"Responses API streaming","limit":1}'
```

Both `--name VALUE` and `--name=VALUE` work. String fields preserve their text, including leading zeroes. Pass numbers, booleans, nulls, arrays, and objects as JSON values. For example, `--items '[1,2]'` passes an array. Use `--name=--literal` for a value beginning with two dashes. For a field with no declared type, valid JSON becomes a JSON value and other text becomes a string.

Undeclared named options are rejected unless the schema explicitly sets `additionalProperties` to `true` or a schema. For fields whose types depend on a schema pattern, reference, or conditional branch, pass a JSON object if help gives no named option. JSON input can include undeclared properties.

Pass `{}` for a call without arguments. With no arguments the tool reports a usage error; stdin is only read when you pass `-`. Plain object schemas require every top-level `required` argument in either input mode. Schemas composed with root `allOf`, `anyOf`, `oneOf`, or a reference are left to the server. Local usage and input errors exit 2, print a message to stderr, and send no tool request.

A successful call prints `structuredContent` when present, including an explicit `null`. Otherwise it prints the `content` array. When that array contains only one unannotated text block, the script prints the text body verbatim.

Pass `--json` to print the full MCP result object, retaining both `content` and `structuredContent` when present, as well as `isError` and `_meta` when supplied. This does not change errors or exit statuses.

Pass `--media-dir DIR` or `--media-dir=DIR` to get the full result and save its image and audio blocks as files. Each saved block has an absolute `path` in place of its base64 `data`. The directory must already exist; otherwise the command exits 2 before sending the call. Files use the tool's filename, a counter, and an extension chosen from a fixed MIME-type table (`.bin` for unknown types). They have mode `0600` and never overwrite existing files. If extraction fails, the command exits 3 with a stderr diagnostic and no JSON on stdout. Files created before the failure may remain.

| Exit status | Meaning | `error.outcome` on stdout |
| --- | --- | --- |
| `0` | The server returned a successful result. | |
| `1` | The server returned `isError: true` or a JSON-RPC error. | `"failed"` |
| `2` | Invalid local usage or input. The helper prints a diagnostic on stderr and sends nothing. | |
| `3` | The call may have run, but the helper did not get a usable result. | `"unknown"` |
| `4` | mcpfs did not send the call, for example because the server was already disconnected. | `"not_sent"` |

JSON-RPC errors preserve the server's `code`, `message`, and optional `data` in the `error` object. Tool errors preserve the server result, including `isError`, and add the `error` object. A call that exits `3` may already have changed remote state. Do not retry it blindly; check what happened first. mcpfs does not retry tool calls.

JSON output defaults to one compact line. Add `--pretty` to indent it, or `--pretty=false` to select compact output. Both JSON modes preserve newlines inside strings as JSON escapes and end the document with a newline. Plain text keeps its original line endings.

Use `--` before a tool field named `help`, `pretty`, `json`, or `media-dir`. For example, `--pretty -- --pretty=false` indents output while sending `{"pretty":false}`, and `-- --help=topic` sends `{"help":"topic"}`.

### Mount cache

Each server keeps up to 256 entries and 16 MiB of resource and skill contents and MIME metadata in memory. Entries live for up to 30 seconds. A resource's shorter `ttlMs` takes precedence, including zero. Discovery builds each distinct skill file once per server. Its paths under `resources/` and `skills/` are hard links to the same inode. Repeated manifest declarations must agree on the file's digest and size. Each open file keeps its own snapshot across expiry and invalidation.

The driver updates a resource's modification time when an open observes different bytes. Reads of identical bytes preserve that timestamp. Attribute lookups use the last observed metadata without fetching the resource.

Each mount retains at most 1 MiB of observed MIME strings. When a new value does not fit, extended attribute lookups fall back to the advertised MIME type, if any.

Each invocation sends at most one MCP request. A tool call clears its server's cached resource and skill contents when it finishes. After an unknown outcome, new opens go to the server without caching the returned bytes for 30 seconds; already open files keep their snapshots. Concurrent opens waiting for the same read share its result, including failures. A later open can retry a failed read.

When a server supports resource subscriptions, the mount watches up to eight recently read, cacheable URIs per server. A resource update evicts that URI, and a resource list change clears the server's cache. The TTL governs freshness when a resource has no active watch. Remount to refresh names and tool schemas.

### Extended attributes

| Attribute | Value |
| --- | --- |
| `user.mcp.uri` | Original resource or skill-file URI |
| `user.mcp.mime_type` | Advertised MIME, updated by a read response when supplied |
| `user.mcp.name`, `user.mcp.description` | Advertised tool or resource name and optional description |
| `user.mcp.input_schema`, `user.mcp.output_schema` | JSON schemas; output schema when advertised |
| `user.mcp.frontmatter`, `user.mcp.digest` | Advertised skill entry metadata and per-file digest, where supplied |

`getfattr -d -m '^user\.mcp\.' PATH` lists metadata. Linux limits individual xattrs to 64 KiB.

## Invocation ABI

Help is embedded in each script as literal data. Bash builtins handle help and split command-line options. The same local mcpfs binary encodes the values as one JSON object and opens the mounted script read-only. The daemon selects the tool by inode. Keep the binary at its original path while mounted.

| ioctl | Linux encoding | Operation |
| --- | --- | --- |
| APPEND | `_IOW('M', 0x70, char[4096])` | Append up to 4,092 JSON bytes. The first four bytes are a little-endian length. |
| RUN | `_IO('M', 0x71)` | Seal the arguments and start one invocation with default result projection. Returns zero on acceptance, without waiting for a result. |
| NEXT | `_IOR('M', 0x72, char[4096])` | Read the next framed chunk of compact JSON. While the call is pending, returns `EAGAIN`. A nonempty frame carries status 1 (JSON), 2 (server reported failure), 3 (verbatim text encoded as a JSON string), 4 (unknown outcome), or 5 (not sent). A zero-length frame means EOF. |
| RUN_JSON | `_IO('M', 0x73)` | Start the invocation in full-result mode. Otherwise behaves like RUN, including failure statuses. |

The kernel copies fixed-size frames between the helper and daemon. Arguments are limited to 8 MiB. Results span as many frames as needed. Independent opens have independent state. Reading or inspecting a script never invokes its tool. Closing the invocation's file handle requests best-effort cancellation of any pending call and frees its buffers.

The five-second default deadline covers sending and waiting for a reply, with up to one extra second for cancellation and result delivery. Set `--request-timeout SECONDS` per server to change the deadline for both tool calls and resource reads. If a stdio pipe closes or blocks a write past the grace period, mcpfs kills the child and retires the session. Stdio limits each incoming JSON-RPC payload to 16 MiB, not including the newline; an oversized reply also retires the session and is reported immediately as an unknown outcome. Streamable HTTP limits each JSON response body and SSE event to 16 MiB.

Tool invocations and resource fetches run independently of the FUSE request dispatcher. Directory listings, metadata, and reads from open files can proceed while an MCP request is pending. The server determines how it handles concurrent requests.

A local FUSE mount admits up to 64 deferred opens and 64 concurrent tool calls. It supports up to 512 open files, 128 MiB of open resource snapshots, and a separate 256 MiB of buffered tool input and output. These allowances leave room for several agents on one mount while bounding what the daemon retains. A virtio-fs connection admits eight deferred opens and eight tool calls and supports 1,024 open files, 64 MiB of open resource snapshots, and 64 MiB of buffered tool input and output.

A resource snapshot counts against the limit for each open handle, even when it shares cached bytes. Opens fail with `EAGAIN` when deferred work slots are full, `EMFILE` at the open-file limit, or `ENOSPC` when the snapshot budget is exhausted. If the helper hits a limit before sending the call, it exits 4 with `not_sent` and names the limit. Closing a file frees its snapshot and any unread tool output. Draining tool output also frees its buffer. If the call ran but its result exceeds the available buffer, `NEXT` returns `ENOSPC` and the helper reports an unknown outcome. Temporary allocations while fetching or decoding responses are not included in the retained-byte limits.

## Tests

The test suite starts its own MCP servers with Python 3. Run the workspace tests and Rust checks from the repository root.

```bash
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

The virtio-fs integration test sends filesystem operations and a tool invocation through shared guest memory and real vhost-user queues. It runs without a VM. Run the live FUSE test separately on a host with `/dev/fuse` and `fusermount3`.

```bash
cargo test --locked -p mcpfs-fusefs --test linux_mount -- --ignored
```

## License

Copyright (c) 2026 OpenAI. mcpfs is licensed under the [Apache License, Version 2.0](LICENSE).
