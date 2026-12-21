# Mouse Bridge

**English** | [한국어](README.ko.md)

Use one mouse and keyboard for several Windows PCs. Push the cursor past the edge of the
screen and it continues on the PC next to it. Copy & paste, files and folders are shared.

![Mouse Bridge window](docs/screenshot-en.png)

## Features

- **Easy to connect.** Type the other PC's IP address or name, press *Connect*, and press *Allow* on that PC. There is no key to type.
- **Reconnects by itself** after a restart, and stays hidden in the tray.
- **One way by default.** Only the PC where you pressed *Connect* controls the others. You can turn this around or allow both ways.
- **Copy & paste** of text, formatted text and images.
- **Files and whole folders** by dragging them to the other screen.
- **Encrypted** links between PCs (X25519 and ChaCha20-Poly1305).
- Up to 4 PCs side by side, several monitors per PC, English and Korean.

## Getting started

1. Get `MouseBridge.exe` (see [Building](#building)) and copy it to each PC. Use the same version everywhere.
2. Start it on both PCs. If Windows asks about the firewall, allow it.
3. On the PC whose mouse you want to use, type the other PC's IP address and press **Connect**.
4. On the other PC, check that the number is the same and press **Allow**.
5. If the picture does not match your desk, press **Swap**.

Quit *Mouse without Borders* first if you use it: two such programs fight over the mouse.

| Hotkey | Action |
|---|---|
| Ctrl+Alt+F1 … F4 | Go to PC 1 … 4 |
| Ctrl+Alt+R | Reconnect |

## If it does not work

- Read the yellow message at the top of the window, if there is one.
- Press **Allow in firewall** once on both PCs. The program uses TCP and UDP port 15110.
- With several monitors, push against the *outer* edge of the outermost one.
- The log is in `%APPDATA%\MouseBridge\log.txt`. It never contains what you copy or type.

## Limits

- Windows run as administrator (such as Task Manager) and the lock screen cannot be controlled.
- Files are copied by dragging, not with Ctrl+C / Ctrl+V.
- Windows 10 and 11, 64-bit.

## Building

Install [Rust](https://rustup.rs) with the MSVC toolchain, then:

```powershell
.\scripts\build.ps1
```

The result is `dist\MouseBridge.exe`, a single file that needs nothing else installed.
Run the tests with `cargo test`. How it works is described in [docs/DESIGN.md](docs/DESIGN.md).

## License

[MIT](LICENSE)

---

An independent project, not affiliated with or endorsed by Microsoft. *Mouse without Borders* is a Microsoft product.
