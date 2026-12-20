# Pons — Claude desktop (and other VM apps) working on Atrium

Status: **accepted 2026-12-20** (Shankar: "yes to all", D1–D6 as recommended; he asked for
"Claude desktop working with minimum friction inside Atrium"). Builds on [homes.md](homes.md) §5.3 (`workspace-exec`, W6),
[dev-tools.md](dev-tools.md) §9, [peregrinus.md](peregrinus.md),
[kernel-hardening.md](kernel-hardening.md) §2 (`vmm` loadable again) and Vaahana's
`docs/electron-user.md`.

## 1. The problem

Claude desktop has no FreeBSD build. It runs under `vaahana user`, in a Linux micro-VM,
with its window shown through Fresco. Proven 2026-12-20 on a Linux KVM host: Chromium's
own sandbox as uid 1000, persistent profile, keyring, Google sign-in through the link
bridge (vaahana `0798c31`, `af1c0fa`).

Inside the VM every tool Claude has (shell, file edits, the Code tab, local MCP servers)
acts on the Linux guest. It cannot see Atrium's files or run Atrium's commands. The VM
boundary is the point: Claude desktop is an untrusted app, so it must not get the host.

**Pons** (Latin: bridge) gives it exactly what an IDE gets on Atrium today and nothing
more: the workspaces the person picked for it, their files, and commands run in their
jails.

## 2. Design

```
 Linux micro-VM (vaahana user, uid 1000)          Atrium
 ┌───────────────────────────────────┐   ┌──────────────────────────────────────────┐
 │ Claude desktop                    │   │ Vaahana runtime jail (app with            │
 │  ├ Chat / Code tab / Cowork-less  │   │   capabilities: vmm, workspace-exec)      │
 │  └ MCP client ── stdio ─┐         │   │  vaahana user (VMM) ── pons-host ──┐      │
 │                 pons-mcp (guest)  │   │        ▲ virtio-console            │      │
 │                         └─────────┼───┼────────┘ port "vaahana.pons"       │      │
 │ /work/<ws>  ◄── FUSE share ───────┼───┼── /work/<ws> (picked, rw) ◄────────┤      │
 └───────────────────────────────────┘   │                         portcullisd: WorkspaceExec
                                         │                         → workspace <ws>'s jail, its uid
                                         └──────────────────────────────────────────┘
```

- **Files.** The picked workspace's `work` is already mounted at `/work/<ws>` in the
  runtime's jail (homes.md §5.3). Vaahana shares it into the VM at the same path with
  `--mount /work/<ws>:/work/<ws>:rw`. Claude's own file tools, and a Code tab session
  opened on `/work/<ws>`, edit the real files. Nothing else of the person's is shared.
- **Commands.** `pons-mcp` is a small stdio MCP server inside the VM, registered in Claude
  desktop's `claude_desktop_config.json`. Its tools:
  - `atrium_workspaces`: the picked workspaces (name, path, toolchains).
  - `atrium_run { workspace, argv, cwd, stdin?, timeout_s? }`: runs `argv` in that
    workspace's jail as its uid via `WorkspaceExec`; returns exit status and output.
  - `atrium_run_start` / `atrium_run_read` / `atrium_run_stop` for long commands
    (builds, servers), output read in pages.
  It forwards each call over a dedicated virtio-console port (`vaahana.pons`) to
  `pons-host`, Vaahana's host side, which is the only thing that talks to portcullisd.
- **No new authority on Atrium.** `pons-host` uses the existing IDE path unchanged:
  `WorkspacePick` (a press in the window, purpose APPROVE) and `WorkspaceExec`. It never
  names a jail or uid, never gets a shell, and can reach only picked workspaces.
  portcullisd stays the only judge.

## 3. Limits (hostile guest)

The guest is untrusted, so `pons-host` treats every frame as hostile (AGENTS.md checklist):

- Frames are length-prefixed, at most 64 KiB; `argv` at most 256 entries and 32 KiB total;
  `cwd` relative with no `..` (portcullisd checks again); workspace must be in the
  picked list read from portcullisd, never from the guest.
- At most 4 running commands per VM; output kept per command up to 8 MiB, then dropped
  oldest-first with a marker; `timeout_s` capped at 3600; closing the process descriptor
  ends a command.
- No environment variables from the guest except `TERM`, `LANG`, `LC_*` and
  `CARGO_TERM_COLOR`; the workspace's own environment applies.
- `WorkspaceAdmin` (`pkg` as root) is **not** reachable from Pons: it needs a press, and
  the guest must never be able to ask for one.
- Every command is logged by `pons-host` (workspace, argv, exit, duration) to the
  runtime's own log, shown in the viewer's status strip while it runs ("Claude is running
  `cargo test` in rust-play").

## 4. Decisions (accepted 2026-12-20, as recommended)

| # | Question | Recommendation |
|---|----------|----------------|
| D1 | How Claude reaches Atrium commands | **MCP tools** (`atrium_run` …). Not a shim that makes the guest's `/bin/sh` run on Atrium: that would break every Linux tool in the VM and hide which side a command ran on |
| D2 | Approval per command? | **No**, the workspace is the box (dev-tools.md §9: "a good box for them, no more"). Picking the workspace is the approval. Optional per-app setting "ask before each command" later |
| D3 | Which jail runs Vaahana for Claude desktop | One **`org.atrium.runtime.vaahana`** runtime per app instance (Peregrinus runtime), capabilities `vmm` + `workspace-exec` (+ network). Its jail name goes into jaild's `[vmm]` and ruleset 36 is pinned to it |
| D4 | Network for the VM | The app's own vnet with `outbound` (claude.ai needs it); the workspace's network stays the workspace's |
| D5 | Where `pons-mcp` and `pons-host` live | Both in the **vaahana** repo (MIT): `pons-mcp` in the guest initrd, `pons-host` beside `vaahana user`; the Atrium side is only the existing portcullisd API |
| D6 | MCP implementation | Hand-written JSON-RPC over stdio (the tool set is tiny), no SDK dependency |

## 5. Build order

1. **P1 (Linux host, no Atrium):** `pons-mcp` + virtio-console port + `pons-host` with a
   stand-in backend that runs commands in a host folder. Claude desktop calls
   `atrium_run` from Chat and from the Code tab. Proves the MCP wiring and limits.
2. **P2:** `pons-host` backend speaking portcullisd's `WorkspacePick`/`WorkspaceExec`
   protocol (portcullis-ipc), tested against portcullisd in the Mac arm64 VM with a
   probe client in place of Vaahana.
3. **P3 (bare-metal Atrium, R9700):** the runtime jail (D3), `vmm` grant, Fresco viewer
   path (`--gui-socket` to frescod), Claude desktop end to end: pick a workspace, ask
   Claude to `cargo test` there.

## 6. What it doesn't do

- No Computer Use (not in Claude desktop's Linux build), so Claude can't drive Atrium apps.
- No Cowork (needs KVM inside the guest).
- No git credentials in the VM: pushes run in the workspace through `atrium_run`, where
  Arca's agent socket already serves granted keys (dev-tools.md §8).
