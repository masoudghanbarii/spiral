# Appearance and Features settings (#4959, slice S3)

Every control on the Appearance and Features tabs now does something that
outlives a restart, or is gone. Choices are kept in `settings.json` under the
Spiral home; a key nobody set behaves as the app did before. "Open settings
file" makes the file where there is none and writes what each key means into
its `_help` entry.

## Wired

| Control | Key | What it does |
|---|---|---|
| Show ligatures in terminal | `show_ligatures` | Off: blocks are drawn without ligatures. |
| Default mode for new sessions | `default_session_mode` | A window, and a project with nothing in it, starts in the agent conversation or the Terminal. |
| Restore windows, tabs, and panes | `restore_on_startup` | Off: nothing is put back at the start; the history file is kept until new work replaces it. |
| Sticky command header | `sticky_command_header` | The command of the block being read stays on top. |
| Warning before quitting | `warn_before_quitting` | Off: quitting stops runs without asking. |
| Quit when all windows are closed | `quit_when_windows_closed` | Off: the app stays in the Dock; a click reopens it, ⌘Q quits. |
| Changelog toast | `changelog_toast` | Says once that the version changed. |
| Default shell | `default_shell` | Runs the Terminal's commands in zsh, bash, sh or the person's own. |
| Working directory | `working_directory` | After a restart: the last folder, the project's or home. |
| Help block in new sessions | `help_block` | An empty Terminal says how to begin. |
| Desktop notifications | `desktop_notifications` | macOS notification when a reply or command ends while no window of Spiral is active. |
| In-app agent notifications | `agent_notifications` | A toast when a reply ends in a session out of sight. |
| Error underlining | `command_error_underline` | Underlines a command the shell's `PATH` does not have. |
| Syntax highlighting | `command_highlighting` | Colors commands, flags, quotes and operators. |
| Middle-click to paste | `middle_click_paste` | Pastes on the command line. |
| Slash commands in terminal mode | `terminal_slash_commands` | Off: `/` is typed instead of opening the commands. |
| Terminal input message line | `terminal_message_line` | The hints above the command line. |
| Audible bell | `audible_bell` | System bell when a command's output has a BEL. |

Compact mode, the jump button, block dividers, the blinking cursor and Zoom
were wired before.

## Removed

Each matrix row says why. Also left out, though the matrix has no row for
them: the input type choice and its prompt chips, the cursor type choice, the
notebook font size, the header toolbar layout, uniform padding, lines scrolled
by the wheel, maximum rows in a block, the reopen grace period and how long a
toast stays. None of them had anything behind it.

`scripts/gen_settings.py` lists what is left out in `REMOVED`; `ROW` drops the
whole setting row a label stands in.
