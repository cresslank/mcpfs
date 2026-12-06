# One MCP server in a QEMU guest

Run from the repository root on x86-64 Linux. The host needs Cargo, Python 3,
QEMU with `vhost-user-fs-pci`, BusyBox, Bash, `cpio`, `gzip`, `ldd`,
`timeout`, and `modprobe`. Use a readable Linux kernel image with virtio-fs
support and matching modules in `/lib/modules`. Compressed modules need the
corresponding host decompressor.

```sh
./examples/qemu-single/run.sh
```

The demo uses `/boot/vmlinuz-$(uname -r)` by default. To boot a different
installed kernel, set `MCPFS_DEMO_KERNEL_RELEASE` to its module release and
`MCPFS_DEMO_KERNEL` to its image path. Set `MCPFS_DEMO_QEMU` to override the
`qemu-system-x86_64` executable. Set `MCPFS_QEMU_MEMORY` (default `1G`) and
`MCPFS_QEMU_CPU` (default `max`) to override guest memory and CPU.

The launcher starts a bundled stdio MCP server and builds a temporary
initramfs containing the guest helper. QEMU runs with software emulation and
no guest network. The guest mounts virtio-fs, searches for tools, reads a
resource and skill, runs `do_stuff --foo 7`, then unmounts and powers off.
`MCPFS_DEMO_PASSED` confirms the guest completed the demo.
