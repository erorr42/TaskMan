# TaskMan

[Русский](README.md)

A small and fast process manager for Windows 10 and 11. It is written in Rust,
consists of a single file and needs no installation.

![Load history](docs/history-en.png)

## Features

- **Processes:** search, sorting, grouping by program or a tree, readable names and icons.
- **Columns:** right-click the table header to choose them: status, publisher, user, GPU load, command line and more.
- **Control:** end a process, a group or a process with its children, change priority, open the file location.
- **Freezing:** pause a program without closing it and let it continue later from the same point.
- **History:** what loaded the processor, memory, disk, network and graphics card over the last 7 days, even while minimized. Right-click a program to open its folder, even after it was closed. The history can be saved as a CSV table for Excel.
- **“Why is it slow?”:** a button that tells in plain words what is in the way right now: the processor, memory, disk, a hot graphics card or a program that hangs, and which program is to blame.
- **Game mode:** the gamepad button at the top. While a game runs, other programs get less of the processor, and the ones you choose can be frozen. When the game closes, everything goes back to how it was. TaskMan does not touch the game itself or the anti-cheat.
- **Launch log:** what was opened and closed, how long it ran and what started it. Helps to find out which window flashed and disappeared. It is on the History tab, under “Launches”.
- **Details:** path, command line, user, rights and what started the process.
- **Network:** the addresses each program is connected to and the ports it uses. If a port is busy, type its number into the search.
- **Services:** which services are running, how they start and which of them are inside `svchost.exe`. As administrator you can start, stop and restart them.
- **Download and upload by program:** two columns in the list and a section in History. Needs administrator rights.
- **File signature:** who released the program, whether the file was altered and whether it runs from a temporary folder. Shown in Details and in the Signature column.
- **Live graphs:** processor (total and by core), memory, disk, network and graphics card, with clock speeds and graphics card temperature.
- **Startup:** everything that starts with Windows, including Microsoft Store apps and third-party scheduled tasks.
- **Locked files:** drop in a file or folder that cannot be deleted to see which process is using it.
- **Run a new task:** a program, folder, file or address, as administrator if you like. Helps when Explorer hangs or closes.
- **Processor limit:** right-click a program to give it a limit (5 to 75%) and to choose its cores.
- **Rules:** the limit, cores and priority can be remembered and set every time the program starts.
- **Warnings:** a Windows notification when a program uses the processor for a long time, when memory is running out or when a new program starts with Windows. Set them up with the “Rules…” button.
- **Keyboard:** arrows, Page Up and Page Down, Home and End move through the list, right and left open and close groups, Enter shows details, Delete ends the process.
- **Mini window:** a strip with processor, memory and graphics card load and its temperature, on top of games and other programs. You can add frames per second (FPS), clocks, disk and network, choose the size and transparency, and let clicks pass through. Set it up with a button in the top bar and drag it anywhere. It never takes focus from the game.
- **Tray icon:** shows processor load while the window is minimized.

![Why is it slow](docs/slow-en.png)

![Game mode](docs/game-en.png)

The data in the pictures is made up.

The light or dark theme follows Windows. The interface is in English and Russian: the first start uses
the Windows language, and the button in the bottom right corner switches it.

## Download

Ready-made programs are in the Releases section.

| File | For |
|---|---|
| `TaskMan-…-x64.zip` | regular 64-bit Windows 10 and 11, Windows 11 on ARM |
| `TaskMan-…-x86.zip` | 32-bit Windows 10 and Windows 10 on ARM |

Unpack the archive and run the program. It has no digital signature, so Windows may show a warning.
To continue, click “More info” → “Run anyway”.

The program has been tested on 64-bit Windows 10 22H2. It should also work on Windows 11, ARM and
32-bit systems, but it has not been tested there yet.

## Good to know

- The program does not go online by itself. Only when you click the version number at the bottom right does it ask GitHub for a newer one. Settings are stored in `%APPDATA%\taskman\settings.txt`.
- Only one window can be open: starting TaskMan again shows it. If TaskMan is open without administrator rights and you start it as administrator, the new window replaces the old one.
- If the program closes because of an error, it says so and leaves the details in `%APPDATA%\taskman\crash.log`. They are not sent anywhere.
- The processor limit is shared by the program and everything it starts, and is lifted when TaskMan closes. The choice of cores lasts until the program itself closes. Parts of Windows cannot be limited.
- Processor load is counted by the processor's own cycles, so it may differ from Windows Task Manager, which sometimes shows much less than there is. If the cycles do not suit a computer, the usual Windows time is used.
- What game mode has changed is written to `%APPDATA%\taskman\game.txt`. If TaskMan closes in the middle of a game, it restores everything the next time it starts. A game that is not started yet is recognised when it fills the screen.
- Rules and warnings work while TaskMan is open, even when minimized. A rule finds a program by its file name.
- A service cannot be stopped while other running services need it: TaskMan names them but does not stop them itself.
- The launch log is not written to the disk and disappears when TaskMan closes. The list is normally checked once a second, so shorter launches are visible only with “Catch launches shorter than a second” turned on. What lives for less than 0.2 seconds may be missed even then.
- TaskMan tells about a new startup item within a few minutes. The items it already knows are in `%APPDATA%\taskman\startup.txt`.
- History is recorded while the program is open and kept for 7 days on this computer only, in `%APPDATA%\taskman\history`. The History tab has a button to erase it.
- Frames per second need administrator rights. TaskMan counts the frame records Windows itself keeps and does not touch the game.
- A frozen program stays frozen after this one is closed. Open it again to unfreeze.
- Parts of Windows that the computer could hang without cannot be frozen.
- Some system processes need administrator rights: use the shield button in the top bar.
- The mini window may not be visible over a game in exclusive full-screen mode. Borderless window mode in the game settings helps.
- The signature check is a hint, not an antivirus. Many ordinary programs are not signed. It works offline, so it will not notice a revoked signature.
- Windows does not give programs the processor temperature: that takes a separate driver, so it is not shown.
- A dash in the GPU column means that Windows does not show this value without administrator rights.
- Dragging files into the window does not work with administrator rights. This is how Windows works.

## Building

You need a recent stable Rust and the C++ tools from Visual Studio Build Tools.

```powershell
cargo build --release
```

## Code signing policy

Releases are not signed yet. We are preparing an application for free code signing for open source
projects. If it is approved, signing will be provided by [SignPath.io](https://about.signpath.io) and
[SignPath Foundation](https://signpath.org), and this section will say:
“Free code signing provided by SignPath.io, certificate by SignPath Foundation”.

- **What gets signed:** only programs built by [GitHub Actions](https://github.com/erorr42/TaskMan/actions) from the code in this repository.
- **Committers and reviewers:** [erorr42](https://github.com/erorr42). Changes from other people are reviewed before they are accepted.
- **Approvers:** [erorr42](https://github.com/erorr42) approves the signing of every release.
- **Privacy policy:** this program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

## License

[MIT](LICENSE). Licenses of the libraries and fonts used are in [THIRD-PARTY.txt](THIRD-PARTY.txt).
The pictures show made-up data.
