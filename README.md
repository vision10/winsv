# winsv

A small native Windows service wrapper written in Rust: it hosts any executable as a Windows service,
configured by an XML file placed next to it.

It started as a replacement for [WinSW](https://github.com/winsw/winsw) v3 inside the
[win-sv](https://github.com/vision10/node-win-sv) npm package and reads the same configuration file. WinSW is the
starting point, not a specification: the aim is to fix what its users report and to improve its weak points.

- One executable of about 500 KB, no .NET, no runtime to install.
- The wrapper cannot die and leave the hosted program running, or the other way round.
- A password never has to appear on a command line.

## Using it

Copy `winsv.exe` under the name of your service and put the configuration next to it: `MyApp.exe` reads `MyApp.xml`.

```xml
<service>
  <id>MyApp</id>
  <name>My application</name>
  <description>What it does</description>
  <executable>C:\Program Files\nodejs\node.exe</executable>
  <arguments>"C:\apps\myapp\server.js" --port 8080</arguments>
  <onfailure action="restart" delay="10 sec"/>
</service>
```

```console
MyApp.exe install --start
MyApp.exe status
MyApp.exe uninstall
```

A command that needs administrator rights asks for them itself (UAC) and returns the output and the exit code of
the elevated run. It is tried first as it is: an account that was given rights on the service needs no
administrator, and a command with nothing to do asks for nothing.

## Commands

Results are reported as **exit codes**: 0 for success, otherwise the Win32 error code.

| Command | Result |
|---|---|
| `status` | prints `NonExistent` (exit 1060), `Inactive (stopped)` (exit 0), or `Active (running)`, `Active (starting)`, `Active (stopping)`, `Active (paused)` (exit 1) |
| `install [--start] [--username U] [--password P \| --password-stdin]` | registers the service, `--start` also starts it; exit 1073 if it already exists |
| `uninstall [--no-stop] [--force]` | stops the service, then removes it; exit 0 when it is not installed. With `--no-stop` a running service keeps running and is removed when it stops |
| `start [--no-wait]` | waits until the service runs; exit 1060 when not installed |
| `stop [--no-wait] [--force]` | waits until it has stopped; `--force` also stops the services that depend on it |
| `restart [--force]` | stop, then start |
| `restart!` | the same, callable from the hosted process itself |
| `refresh` | applies the file to the installed service (name, description, start mode, dependencies, failure actions) without reinstalling; the account is left alone |
| `--version` | prints the version |

Every command that changes the service accepts `--no-elevate`: no UAC prompt, exit 5 when Windows refuses.
A path to the configuration file can be given after the command when it is not next to the executable.
A file that cannot be read fails every command with exit -1.

### The password of the service account

`install --username corp\bob --password-stdin` reads the password from the first line of the standard input,
also when the command has to ask for administrator rights. In the file, `<prompt>console</prompt>` asks for it
on the console and `<prompt>dialog</prompt>` in the credentials dialog of Windows. `--password` on the command
line still works, but other processes can read it while the command runs.

`LocalSystem` (the default), `LocalService`, `NetworkService`, managed accounts (`name$`) and `NT SERVICE\name`
need no password. Any other account is given the right to log on as a service, unless the file says
`<allowservicelogon>false</allowservicelogon>`.

## What the service does

- Arguments, `<env>` variables and `<workingdirectory>` reach the process. `%NAME%` in a value is replaced by
  that environment variable; `%BASE%` is the folder of the configuration file and `%SERVICE_ID%` the id.
- **Stop is graceful**: the process receives Ctrl+C (Node.js sees `SIGINT`) and has `<stoptimeout>` (default 15 s)
  to finish. Then it is killed, with everything it started.
- **Recovery is left to Windows**: when the process dies with a non-zero exit code, the wrapper exits without
  reporting a clean stop and the service control manager applies the `<onfailure>` actions. An exit code of 0
  is a normal stop.
- If the wrapper itself is killed, the process and what it started are killed with it.
- With `<keepDetached>true</keepDetached>`, processes that detached themselves from the service are not stopped
  with it (in Node.js: `spawn(..., { detached: true })` followed by `unref()`). Those still attached are.
  In this mode they also survive the wrapper being killed.

## Configuration

Durations are written `10 sec`, `5 min`, `1 hour`, `1 day`. Relative paths are relative to the configuration file.

| Element | Meaning |
|---|---|
| `id`, `name`, `description` | service name, display name, description; `id` is required |
| `executable`, `arguments` | what to run (required) and its command line, which may be written on several lines |
| `startarguments`, `stopexecutable`, `stoparguments` | a service stopped by running a command instead of Ctrl+C |
| `workingdirectory` | default: the folder of the configuration file |
| `env name="" value=""` | environment variable, repeatable |
| `priority` | `idle`, `belownormal`, `normal`, `abovenormal`, `high`, `realtime` |
| `stoptimeout` | default `15 sec` |
| `startmode`, `delayedAutoStart` | `automatic` (default), `manual`, `disabled`, `boot`, `system` |
| `depend` | a service that has to start first, repeatable |
| `onfailure action="" delay=""`, `resetfailure` | `restart`, `reboot` or `none`, up to three; the failure count is forgotten after `resetfailure` (default `1 day`) |
| `serviceaccount` | `username`, `password`, `prompt` (`dialog` or `console`), `allowservicelogon` |
| `securityDescriptor` | who may control the service, in SDDL |
| `prestart`, `poststart`, `prestop`, `poststop` | a process to run at that moment: `executable`, `arguments`, `stdoutPath`, `stderrPath`. `poststop` also runs when the process ends by itself. After the start, `SERVICE_PID` holds the id of the hosted process, also for `stopexecutable` |
| `preshutdown`, `preshutdownTimeout` | more time to stop when Windows shuts down |
| `autoRefresh` | default `true`: a changed file is applied the next time the service is started, stopped or restarted |
| `interactive` | allow the service to interact with the desktop (LocalSystem only) |
| `keepDetached` | see above |
| `logpath`, `log` | see below |

### Logs

The output of the process goes to `<id>.out.log`, its errors to `<id>.err.log`, and what the wrapper does to
`<id>.wrapper.log`, in the folder of the configuration file or in `<logpath>`.

```xml
<log mode="roll-by-size">
  <sizeThreshold>10240</sizeThreshold>
  <keepFiles>8</keepFiles>
  <timestamp>true</timestamp>
</log>
```

| Mode | Files |
|---|---|
| `append` (default) | kept from one run to the next |
| `reset` | emptied when the service starts |
| `roll` | the files of the previous run are renamed to `.old` |
| `none` | the output is discarded |
| `roll-by-size` | a new file over `sizeThreshold` KB (default 10240); `keepFiles` old ones (default 8) as `<id>.0.out.log`, `<id>.1.out.log`...; 0 keeps none |
| `roll-by-time` | one file per period, `<id>_<date>.out.log`, the date formatted by `pattern` (`yyyyMMdd`, `yyyyMMddHH`...) |
| `roll-by-size-time` | a new file over `sizeThreshold` KB and every day at `autoRollAtTime` (`HH:mm:ss`); old ones as `<id>.<date>.#0001.out.log` |

Options for every mode:

| Element | Meaning |
|---|---|
| `combine` | `true`: the errors go to the same file as the output |
| `timestamp` | `true` or a date format: the date in front of each line (default format `yyyy-MM-dd HH:mm:ss.fff`) |
| `rollOnStart` | `true`: the size based modes start a new file each time the service starts |
| `keepFiles` | for the time based modes: older dated files are deleted |
| `wrapper` | `false`: no `<id>.wrapper.log` |

## Differences from WinSW

Fixed or added, with the WinSW issue behind each one:

- The wrapper cannot crash and leave the program running, nor stop logging because a file could not be rolled
  (#1088, #482, #842, #894). The service state follows the process (#969, #1136).
- Commands are tried before asking for administrator rights; `restart!` works for a service that does not run
  as an administrator (#1533, #733).
- `uninstall` stops the service first (#164); `install --start` (#1038).
- The password can be given on the standard input (#844); built-in accounts by their short name (#504, #971).
- Relative `<logpath>` and `<workingdirectory>` (#896), arguments on several lines (#865), `SERVICE_PID` (#217).
- Logs: one combined file (#350, #917), timestamps (#274), a limit of files for the time based modes (#182),
  a new file at each start (#650), no wrapper log (#39, #775, #882), `keepFiles` 0 (#1052).
- An option to leave detached processes running (#990).

Left out: `<download>`, extensions, YAML, the `customize` command, event log entries, `zipOlderThanNumDays`.

## Building

```console
cargo build --release
```

The executable is `target\release\winsv.exe`. Any Rust toolchain for Windows works; `windows-sys` is kept at 0.59
so that the GNU toolchain (`stable-x86_64-pc-windows-gnu`, no Visual Studio needed) can link it.

GitHub builds it as well (`.github/workflows/ci.yml`), for 64 bit Windows (`winsv.exe`) and 32 bit Windows
(`winsv-x86.exe`): every push to `main` is tested and the executables can be downloaded from the run page, under
Artifacts. Pushing a tag named after the version in `Cargo.toml` (`v0.1.0`) publishes them with their SHA-256 as
a release. For a 32 bit build of your own: `cargo build --release --target i686-pc-windows-msvc`. The tests there use the `main` branch of
[win-sv](https://github.com/vision10/node-win-sv).

## Tests

```console
cargo test                      unit tests
node tests/behaviour.js         real services; asks for administrator rights once
```

`tests/behaviour.js` uses helpers from the win-sv repository, expected next to this one (or set `WIN_SV_REPO`).
The contract with win-sv is tested from that repository:

```console
cd ..\node-win-sv
set WIN_SV_EXE=..\winsw\target\release\winsv.exe
npm run test:acceptance
npm test
```

Not yet run against a real system: a real user account as service account (and with it the right to log on as
a service), the credentials dialog, `<securityDescriptor>`, `<stopexecutable>`, `--force` with dependent services,
a roll over a real date change.

## License

[MIT](LICENSE). The configuration format and the behaviour it describes come from [WinSW](https://github.com/winsw/winsw) (MIT).
