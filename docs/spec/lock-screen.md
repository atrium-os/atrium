# Lock screen

Status: built and gated in a VM 2026-11-13 (§4); the full run with vestibulum and a real key is next. Shankar asked for "unlock with a security key on
the lock screen"; there was no lock screen. This fills in vestibulum.md §2.2 (session
unlock) with what each part does. Sigillum's side is sigillum.md §12 and §16.6.

## 1. What it is

Locking hides the session's windows and its input, and shows the lock screen until the
session's own user verifies again. Apps keep running (vestibulum.md §2.2). Removable media
is unmounted while locked (device-assignment.md §4.6, already built on the lock file).

## 2. Who does what

| part | job |
|---|---|
| Forum (forum-bar) | a **Lock** button; sends `{"op":"lock"}` to ostiarius's lock-only socket, `/atrium/sockets/ostiarius-lock/lock.sock`, which the new `session-lock` capability mounts (restricted: the bar only). |
| ostiarius | owns the lock. `lock` writes the seat's lock file (`/atrium/sockets/ostiarius/session-locked`, naming the user), tears down the old login screen's jail and launches vestibulum with `--lock USER`; if that launch fails the lock is lifted again (nothing could unlock it). `unlock { password }` or `unlock_with_key` clear it. The lock socket passes a `lock`, and only that, on to the control socket as ostiarius's own uid, which the control socket lets do `lock` alone; only vestibulum (owned by `_login`) may do anything else. |
| frescod | enforces it. While the lock file names the active user, it composes and routes input to only the lock screen's windows (vestibulum's uid) and Sigillum's sheets; every other window is off screen (out of the z-order, not hit, not focused), the WM's background is not drawn, gamepad claims pause. |
| vestibulum (lock mode) | "Locked: {user}", the password field, **Unlock**, and **Use a security key**, which sends `unlock_with_key`; Sigillum's sheet then asks for the key (or the passcode). It exits once ostiarius answers ok. |
| sigillumd + sigillum-ui | the key ceremony and its sheet, as for every `VERIFY_USER` (§16.6). |

frescod enforces the lock, not Forum, because Forum is the user's session: a lock that a
compromised or crashed Forum could lift would be no lock. frescod reads the lock file
ostiarius writes; it does not trust any client to tell it the screen is locked or unlocked.

## 3. frescod, in detail

- `Compositor::set_lock(Some(uids))` engages: every window whose owner uid is not in
  `uids` (an unresolved owner, 0, is never in it) leaves the z-order and is marked hidden;
  their pop-ups are dismissed; focus moves off them. Windows created while locked start
  hidden. `set_lock(None)` puts them back in the order they had, and slots follow their
  parents. A window the lock hid is never shown by a raise, a focus change, a slot bind or
  `keep_shown` while the lock holds, since those act only on windows in the z-order or
  refuse hidden ones.
- Each frame frescod reads the lock state (polled at most every 100 ms) and calls
  `set_lock`. The allowed uids are vestibulum's (the launch registry's uid for
  the session component `org.atrium.vestibulum` owned by `_login`, not an app of that name) and the sheet uids
  (`activation::sheet_uids`).
- Window 0 (the WM's background) is drawn blank while locked; the pointer over it goes
  nowhere.

### 3.1 Several people signed in (built 2026-12-29)

Only the person the seat file names is at the machine; the others' programs run on. `Compositor::set_seat`
follows that file the way `set_lock` follows the lock file, each frame and at once on a change:

- **Windows.** A window whose owner's uid the launch registry gives to somebody else is off screen, by the same
  mechanism as under the lock: apps, the bar, the dock and the notifications alike, and also one that opens while
  its person is away. With nobody in the file (the login screen) that is every person's windows. The login screen
  and the system's accounts (uids below 1000 and above 65000: a trusted sheet, a system service) belong to
  nobody and are shown. A uid from 1000 to 65000 that the registry doesn't list runs for the person whose own
  account it is; one that is no account's, or that the registry lists for two people, is hidden and logged once.
- **What is missing.** A seat file that is gone or can't be read is the login screen. Only where ostiarius never
  opened a login screen (the registry has no `_login` session line) is there no session layer and no rule. A
  registry that can't be read any more keeps what was known; one that never could hides every window but the
  system's.
- **Window managers.** Ostiarius ends the one of a person who leaves the seat ([ostiarius-privsep.md](ostiarius-privsep.md)).
  frescod doesn't rely on that: the one of somebody who is away hears no key,
  pointer or window event of the one in front, and frescod refuses what it asks for (a layout, a picture of the
  screen, monitors, pads, the appearance). When it lists the windows it gets its own person's, so it forgets
  nothing. On the way back it is told that a window appeared, and lays its person's windows out again.

Not covered: a trusted sheet that an away person's app asks for is shown to the one in front.

## 4. As built (2026-11-13)

- `fresco-scene-server/src/window/lock.rs` (`set_lock`, `locked_out`, the lock's keyboard
  window) and its tests: the session hidden and restored in order; nothing (raise, focus,
  slots, new windows, windows whose uid arrives late) shows a session window while locked;
  no allowed window means keys go nowhere.
- `frescod/src/lock.rs` (the lock files, polled every 100 ms; `FRESCOD_SEAT` overrides the
  seat path), the frame loop (`set_lock`, no window 0 while locked), `socket_server::route`
  (input to the owner alone while locked, nothing to the WM), gamepad claims of hidden
  windows paused.
- ostiarius: `lock_screen`, `control::Access`, `spawn_lock_socket` (`OSTIARIUS_LOCK_SOCK`,
  `none` off) and tests (the lock screen launched, the session may only lock, a failed
  launch lifts the lock, the lock socket passes on `lock` and nothing else).
- vestibulum `--lock USER`; forum-bar's Lock icon; `session-lock` in portcullis-toml,
  -policy and -jail (mounts `ostiarius-lock/`), tests.
- FreeBSD tests (Mac VM, 2026-11-13): ostiarius --lib 22/22, portcullis-jail devfs 4/4,
  frescod 60/60.
- VM gate `scripts/vm-lock-check.sh` (headless frescod, direct and split): 22/22. While
  locked no pixel of the app or the WM (red 0.000, green 0.000; blue 1.000 direct, 0.967
  split), a key reaches only the lock screen; another user's lock file locks nothing; on
  unlock the app is back on top and gets keys.
- Real hardware FIDO2 check (2026-12-06, Vaahana `arm64` HVF USB passthrough `--pci --xhci --usb host:1050:0406` of Yubico YubiKey FIDO+CCID through jailed `atrium-dispensatord` + `atrium-sigillum-fido-0`): `sigillum-real-key-ceremony.sh` (register + assert) and `sigillum-real-key-unlock.sh` (`EnrolKey` PAM passcode + PIN + touch -> `KeyEnrolled`, `VerifyUser` PIN + touch -> `Verified { SecurityKey, KeyUv }`, `sign_count` `3 -> 6`) both PASSED.
- Full end-to-end headless gate `scripts/lock-screen-e2e-vm-check.sh` (2026-12-06, FreeBSD 16 `arm64` HVF): **11/11** (`portcullisd` with `libpam`, `ostiarius`, `sigillumd`, `sigillum-ui`, `navigator-softkey` PIN `4711`, `EnrolKey` as `org.atrium.curia`, `0600 _sigillum` store & cross-user `ListKeys` refusal, `vestibulum --lock` -> `"Use a security key"` -> `sigillum-ui` Verify sheet -> unlock clearing `session-locked` with `sign_count` `1 -> 2`, Curia Devices page Security Keys screenshot, and passcode-confirmed `RemoveKey`).

### 4.1 A screen that ends too early (built 2026-12-28)

Vestibulum's process ends after a sign-in and after an unlock. If it ends in any other way, there would be no way
in: nobody is signed in, or the session stays locked, as it must. So ostiarius watches each login and lock screen
it opens (`control::watch`). When one ends, it looks at what is needed now: nothing but clearing its jail away while an unlocked
session is in front, the lock screen for its person while it is locked, and the login screen otherwise. It waits
1 s first, and twice as long after each screen that lasted under a minute, up to 32 s. A screen that can't be
opened counts as one that ended. After a sign-out the login screen opens at once.

The watch tells ostiarius's own control socket, as `ended` with the number of that launch, so that word of one
that has since been replaced does nothing. Only ostiarius's own uid may send it. An app's way to that socket is
the lock socket, which passes on `lock` alone.

Checked on an installed system by `scripts/installer-apps-vm-check.sh`: the lock screen killed with SIGKILL comes
back as the lock screen of the same person, and the login screen comes back too.

## 5. Not in this step

Auto-lock on idle and on lid close; a lock keyboard shortcut; fast user switching from the
lock screen; showing the time and notifications on it.
