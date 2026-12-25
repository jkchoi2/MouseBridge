# How Mouse Bridge works

| File | What it does |
|---|---|
| `src/input.rs` | Mouse and keyboard hooks, handing control from PC to PC |
| `src/net.rs` | Finding, dialing and approving PCs; the encrypted link |
| `src/proto.rs` | Messages between the PCs |
| `src/pairing.rs` | Each PC's identity and the key a pair shares |
| `src/core.rs` | Settings, arrangement, control direction, log |
| `src/clip.rs` | Clipboard sharing |
| `src/files.rs` | Dragging files and folders |
| `src/app.rs`, `src/tray.rs`, `src/cursor.rs` | Window, tray icon, cursor shapes |
| `src/system.rs` | One copy at a time, display scaling, firewall |
| `src/admin.rs` | Running as administrator, and the helper for dragged files |
| `src/lang.rs` | English and Korean texts |

## Connecting

- Each PC makes a secret identity once (X25519). It announces its name and public identity on UDP 15110 every 3 seconds and listens on TCP 15110.
- A connection request shows *Allow* / *Deny* and a 4-digit number on both screens. The link key is the SHA-256 of the shared secret and both public identities. Every message is sealed with ChaCha20-Poly1305 and a random nonce.
- After the introduction, both PCs say whether the other one is approved, so a link that merely breaks is never taken for a refusal. Approved PCs are dialed every 3 seconds, unapproved ones every 30.
- If both PCs dial at once, both keep the link dialed by the smaller public identity. A link older than 5 seconds is always replaced, so a restarted PC gets in at once.
- The protocol version must match (`net::VERSION`). Raise it whenever a message changes in a way older versions can't read.
- The sealed Hello carries what a PC can do (`proto::FEATURES`). From 4 on, messages over 64 KB (large copied images) go as `Part`s, so mouse and keys go in between instead of waiting behind them. Older PCs get such messages whole.

## Arrangement and direction

- The left-to-right order and the control direction travel together with a time stamp; the newer one wins, and on a tie the PC whose name sorts first. If a PC adds something of its own while merging, it raises the stamp, so two PCs can't correct each other forever.
- `OneWay(name)`: only that PC may steer. A PC refuses messages from any other PC for entering, moving, clicking and typing, but always accept *releasing* a key or button, so nothing gets stuck.
- `BothWays`: the keyboard follows whichever mouse was used last.

## Hooks

- Windows drops a low-level hook that answers too slowly. The hooks therefore only read a few atomics and hand events to a worker thread. A watchdog reinstalls a dropped hook; each hook has its own flag for this.
- The hook reports the current position plus the movement, not limited to the screen. The movement is therefore always "reported point minus `GetCursorPos`".
- A screen side leads to another PC when no monitor overlapping it in height lies beyond it.
- Right after crossing, the side the cursor came in through needs 16 px of push to cross back, until the cursor has been 24 px inside (`edge_guard`). Before this, 45% of crossings came straight back within a second because the hand wobbled at the edge.
- Input that another program injected (flag `LLMHF_INJECTED` / `LLKHF_INJECTED` without this program's mark: remote desktop tools, macros) is never swallowed and never crosses. A click from it while steering another PC brings the mouse back.
- The hook reports movement after pointer acceleration (measured), so the other PC moves exactly as far as this one would. `move_abs` maps pixels with `* 65535 / (size - 1)`, which was measured exact on every tested point.
- The worker and link threads run at high priority; the hooks at time-critical.

## Administrator programs

- Windows does not call the hooks of an ordinary program while the active window belongs to a program with more rights (measured: 0 of 40 moves, against 40 of 40 for a hook run as administrator). Reinstalling the hook does not help.
- `--admin-install` (after the Windows question) copies the program to Program Files, where ordinary programs can't replace it, and makes a scheduled task without a trigger that runs it with the highest rights. Every ordinary start, also the one from the *Run* list, only runs this task. `--admin-remove` undoes all of it.
- Copies signal each other with named events: anyone may ask for the window, only an administrator may ask it to quit.
- Explorer can't drop on an administrator's window, so `--catcher`, a helper with Explorer's rights, holds the catcher window and opens the folder with received files. It talks through its standard input and output and ends with the main program.

## Lock screen

- Administrator mode is the default: the first start by the person (not the hidden start with Windows) that finds no installed copy asks Windows once (`admin_offered` in the settings). *No* leaves the ordinary way; the Settings option still turns it on.
- The lock and sign-in screens live on the secure desktop (`WinSta0\Winlogon`); nothing in the person's session can put input there, even as administrator.
- `--admin-install` also installs the service `MouseBridgeSvc` (LocalSystem, `--service`). Every 2 seconds it makes sure the active console session has an agent (`--secure-agent`): the same file with the service's rights, its token moved to that session, started on `winsta0\winlogon`.
- While the input desktop is not `Default`, `send_mouse` and `key` send 20-byte records through `\\.\pipe\MouseBridge.Secure.<session>`; the agent follows the input desktop and calls `SendInput`.
- The pipe only admits SYSTEM and elevated administrators, and the agent only serves the installed file. The program only talks to a pipe whose server runs as SYSTEM, so a program that takes the name first can't read a password typed there.
- `MouseBridge.exe --secure-selftest <file>` (installed copy, as administrator) locks the PC, moves the cursor through the agent and writes down what happened.

## Clipboard

- The clipboard's change counter is checked every 100 ms, and a copy is sent once it has been still for 300 ms.
- The program's own writes are recognised by that counter, and equal copies by their hash.
- A cryptocurrency address on its own raises a warning naming the program that wrote it: malware that swaps copied text for such an address is common.

## Files

- An almost invisible window under the cursor at the screen side learns which files are being dragged.
- Files go in 64 KB pieces, after mouse and keyboard messages. Unsafe paths are refused, links are skipped, and incomplete files are removed.

## Testing on one PC

`cargo build --features testmode` makes a copy that reads commands from standard input (see
`src/testmode.rs`) and touches no real mouse, keyboard or clipboard. With different `MB_NAME`,
`MB_HOME` and `MB_BIND` (127.0.0.2, 127.0.0.3) and `MB_PEERS=NAME=ip,NAME=ip`, two of them
connect to each other.

`mouse_bridge.exe --screenshot file.png [--tab settings]` saves a picture of the window.
