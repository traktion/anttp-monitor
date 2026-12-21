# AntTP Monitor

AntTP Monitor is a terminal-based application (TUI) used to monitor the status of an [AntTP](https://github.com/traktion/antftp) instance. It provides a real-time view of commands being processed by AntTP, allowing users to track their progress and inspect details.

## Features

- Real-time monitoring of AntTP commands.
- Shows each command's queue, state and stage (e.g. `RUNNING / PAYING`), its attempt once it has been retried, and how many of its chunks are stored.
- Commands that need attention stand out: failed commands are red, and blocked, retrying or payment-checking ones are yellow. The state and stage say the same in words.
- Commands resumed from disk after a restart are marked with `↻`.
- Less important columns are hidden on narrow terminals.
- Filtering commands by state (Waiting, Running, Completed, Aborted, Failed). AntTP does the filtering, so no matching command is missed.
- Pages through long command lists, 100 commands at a time, showing the number shown out of the total.
- The selection stays on the same command as the list changes.
- Detailed view for individual commands, which updates while it is open: queue, stage and when it last changed, the commands it is blocked by, retries and the countdown to the next one, any error, whether it was restored from disk, its payload, progress and payment batches.
- Performance metrics such as waiting and running durations.
- Shows the connection status, and reconnects to AntTP automatically.

## Connection

The application connects to a local AntTP instance via gRPC. By default, it attempts to connect to `http://localhost:18887`. Ensure your AntTP instance is running and accessible at this address.

AntTP 0.27.24 or later is needed, as it reports the queue, stage, retries, errors and progress of each command, and pages and filters the list.

The connection status is shown on the bottom line. If AntTP can't be reached, the reason is shown and the monitor keeps trying, so it doesn't need to be restarted. If the connection is lost, the last known commands stay on screen, marked as `OUT OF DATE` with the time of the last successful refresh, and their running times stop until the monitor reconnects.

## Usage

Run the application using Cargo:

```bash
cargo run
```

### Keyboard Commands

The following keyboard commands are available within the application:

| Key                            | Action |
|--------------------------------|--------|
| `q`                            | Quit the application |
| `↑` / `k`                      | Move selection up, on to the previous page at the start of this one |
| `↓` / `j`                      | Move selection down, on to the next page at the end of this one |
| `PgDn` / `PgUp`                | Next / previous page of commands |
| `Enter`                        | View details of the selected command |
| `Backspace` / `Left` / `Enter` / `Esc` | Close the command details view |
| `↑` / `↓` / `PgUp` / `PgDn` / `Home` | Scroll the command details view |
| `d`                            | Filter: **Default** (show Waiting and Running commands) |
| `w`                            | Filter: **Waiting** commands |
| `r`                            | Filter: **Running** commands |
| `c`                            | Filter: **Completed** commands |
| `b`                            | Filter: **Aborted** commands |
| `f`                            | Filter: **Failed** commands |
| `a`                            | Filter: **All** commands |

### Command States

The State column shows the state and, where there is one, the stage:

| State | Stages |
|---|---|
| `WAITING` | `OFFLINE` (restored, waiting for a network connection), `QUEUED`, `BLOCKED` (waiting for the commands it is blocked by) |
| `RUNNING` | `EXECUTING`, `BATCHING`, `QUOTING`, `PAYING`, `STORING`, `CHECKING_PAYMENT` (following up a payment with an unclear outcome), `RETRYING` |
| `COMPLETED` | |
| `ABORTED` | `DUPLICATE` (identical to the last successful command on its queue) |
| `FAILED` | See the error in the details view. An `UNRESOLVED` error means the write was paid for, or may have been, so it is kept on disk to be tried again. |

States and stages added to AntTP later are shown by number, e.g. `STAGE 12`.

## Screenshots

![anttpmon.png](anttpmon.png)

## Development

### Running Tests

To run the unit tests:

```bash
cargo test
```

Unit tests are located at the bottom of the associated production code files.
