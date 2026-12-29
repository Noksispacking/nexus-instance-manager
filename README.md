<img src="crates/nim-app/assets/logo.png" alt="Nexus" width="160">

# Nexus Instance Manager

Run several Roblox clients on one Windows PC and see them all live in one window. Each
instance has its own Windows session and its own local account. Click one to open it large
and play it with your keyboard and mouse.

![The manager's All instances page: live previews of running instances, with each one listed in the sidebar](crates/nim-app/assets/screenshot.png)

*The manager, shown with made-up instances and pictures.*

## Requirements

- 64-bit Windows 10 (version 1809 or later) or Windows 11, any edition. "N" editions also
  need Microsoft's Media Feature Pack.
- A CPU with AVX2: most Intel Core CPUs since 2013 and AMD CPUs since 2015.
- About 3 GB of RAM, 3 GB of disk space and 0.8 GB of graphics memory for each instance.

The setup wizard checks your PC and estimates how many instances fit.

## Install

1. Download `Nexus-Setup.exe` and `SHA256SUMS.txt` from
   [Releases](https://github.com/Noksispacking/nexus-instance-manager/releases).
2. Check that this prints the installer's hash from `SHA256SUMS.txt`:

   ```powershell
   (Get-FileHash .\Nexus-Setup.exe).Hash.ToLower()
   ```

3. Open the installer and accept the permission prompt. It is not code-signed yet, so
   Windows SmartScreen may warn you: choose **More info**, then **Run anyway**.
4. Leave **Open Nexus Instance Manager** ticked. The setup wizard opens, prepares Windows
   and creates your instances.

### What it changes on your PC

- Before anything else, a first install makes a Windows System Restore point, so that you
  can go back. If System Protection is off for the Windows drive, it is turned on for this.
  If Windows can't make a restore point, nothing is installed.
- It installs a Windows service and creates a local Windows account, `nim-<name>`, for each
  instance.
- It turns Remote Desktop on, with TLS and Network Level Authentication required.
- It patches Remote Desktop in memory with TermWrap, so that Windows allows several
  sessions at once. No Windows file is changed. If Remote Desktop
  does not run with the patch, Windows' own is put back. Antivirus programs may flag the patch.
  You can turn it off in **This PC > Checks** (instances then can't run on Windows Home or
  Pro), and uninstalling removes it.

Passwords and Roblox sign-ins are stored encrypted on your PC.

### Several Windows users on one PC

Install it once. Everyone who signs in to Windows on the PC can open it from the Start menu,
at the same time as others, and sees and controls the same instances. That includes people
without administrator rights: they can also see the instances' Windows passwords and open a
browser signed in to the saved Roblox accounts. Only the Windows accounts of the instances
themselves are kept out.

## Use

> [!IMPORTANT]
> Whenever an instance starts or reconnects, Roblox closes in **every** session on the PC,
> your own included. Start all your instances before you play. The manager asks first when
> an action of yours would close Roblox.

- **Add an instance:** choose **Add instance** in the sidebar, then a name, what to install
  (Roblox, Corestrap or nothing) and a Roblox account. You sign in on Roblox's own page.
- **Play:** click a preview. The keyboard and mouse then go to that instance, and copy and
  paste work in both directions. Windows shortcuts such as Alt+Tab stay with your PC.
- **Start, stop, restart or remove:** use the instance's page, or right-click it.
  Removing an instance deletes its Windows account and everything in it.
- **Join a private server:** save its link in **Settings > Private servers**, pick it for an
  instance and choose **Join**. Or right-click the instance and choose **Join a server** to pick
  a saved server or paste a link, and to launch it in the instance or on your own desktop.
- **Tune performance:** set preview size and rate, session quality and Roblox's frame rate
  in **Settings**. **This PC > Usage** shows what each instance uses.

| Keys | Action |
|---|---|
| `Ctrl`+`1` to `Ctrl`+`4` | All instances, Activity, This PC, Settings |
| `Ctrl`+`↑` / `Ctrl`+`↓` | Previous or next instance |
| `Ctrl`+`N` | Add an instance |

## Troubleshooting

Start with **This PC > Checks**, which lists what needs your attention, and **Activity**,
which shows the logs.

| Problem | What to do |
|---|---|
| The service is not running | Start it from **Settings > Setup**, or run `Start-Service NexusInstanceManager` in PowerShell as administrator. |
| "This Windows user is not allowed to use the NIM service" | The manager was opened inside an instance, or as an account that isn't a person's. Everyone who signs in to this PC can use it, but not the Windows accounts of its instances. |
| An instance stays on `Signing in` or `Retrying` | Hover over its state to see the error, then look at **This PC > Checks**. |
| An instance shows `Not responding` | If its picture is frozen, restart it from its page. |
| Roblox is installed but not signed in | Update Nexus Instance Manager, or sign in to Roblox inside the instance. |
| Remote Desktop Services is not installed | Run `sfc /scannow`, then `DISM /Online /Cleanup-Image /RestoreHealth` as administrator, and restart. If it is still missing, repair Windows with its installation media. |

When you report a problem, choose **Activity > Export diagnostics** and send the zip it saves
in Downloads. It holds the logs and this PC's graphics and Remote Desktop details. Passwords,
Roblox sign-ins, private server codes, and the names of accounts, instances and the PC are
taken out. If the manager doesn't open, the logs are in
`%ProgramData%\nexus-instance-manager\logs` and `%LOCALAPPDATA%\nexus-instance-manager\logs`;
those still hold names. **Activity > Copy logs** copies just the newest log file of the
manager and of the service, to paste as two files, with the same taken out.

## Update

Each time you open Nexus, it looks for a new version on GitHub and downloads it. While no
instance and no Roblox is running, it installs them by itself and opens again. Otherwise it
shows **Restart and update** and waits for you, because running instances reconnect, which
closes Roblox. Your instances and settings are kept.

To look again, choose **Check for updates** in **Settings > Updates and about**. You can
turn automatic installing off there too. You can also run the new version's installer yourself.

## Uninstall

Open **Settings > Apps > Installed apps** in Windows, find **Nexus Instance Manager** and
choose **Uninstall**. You can remove only the programs, or also the instances, settings and
logs. The Windows settings it changed, Remote Desktop included, return to how they were
unless you turn that off or changed them since. The sleep setting stays as it is.

## Build from source

You need [Rust](https://rustup.rs) and the Visual Studio Build Tools with the C++ workload.

```powershell
.\build.ps1
```

This builds the programs, installs them and opens the manager.

With [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`),
it also makes the installer, `Nexus-Setup.exe`, in `dist`. To make only the installer and
install nothing, run `.\build.ps1 -NoInstall`.

## Licence

Copyright (c) 2026 Noksispacking. Licensed under the [Apache License 2.0](LICENSE).
Third-party components keep their own licences, listed in `THIRD_PARTY_NOTICES.txt` in each
release.
