# Real Claude Code screens

Each file is one emulated screen of Claude Code 2.1.142, captured through Argus
itself (`argus-cli screen`) at 120x30 unless the table says otherwise, one row per line. They are the evidence
the rules in `manifests/claude-code.json` are tested against. A rule that only
passes against a screen someone typed from memory has not been tested.

How each was reached:

| File | What happened just before |
|---|---|
| `idle-welcome` | A fresh session in a new folder, settled at its input box |
| `working-spinner` | Asked to create a file; thinking, spinner running |
| `working-spinner-hyphen` | The same moment with the verb `Dilly-dallying`, chosen through `spinnerVerbs` in the project's settings. It is one of Claude Code's own |
| `working-spinner-words` | The same, with a phrase a user could have put there: `Running the tests` |
| `working-tasks-queued` | A turn with a task list, and two messages sent meanwhile. 50 rows |
| `working-tasks-plan-mode` | A turn with a task list, in plan mode. 40 rows |
| `permission-create-file` | Asked to create `hello.txt`: the file-write prompt |
| `idle-after-approve` | `argus-cli approve` on that prompt: the file was written |
| `idle-with-suggestion` | Idle, with Claude Code's suggested next prompt greyed into the input box |
| `idle-long-draft` | A turn that ended while nine lines sat unsent in the input box. 50 rows |
| `idle-renamed` | Answered and idle after `/rename probe-name`, in plan mode. 40 rows |
| `permission-bash` | Asked to run `mkdir probe-dir`: the shell-command prompt |
| `idle-after-deny` | `argus-cli deny` on that prompt: cancelled, nothing created |
| `signed-out` | Sent a prompt on a machine whose Claude Code login had expired |
| `question-menu` | Asked to use its AskUserQuestion tool: a multiple-choice question |
| `question-menu-tasks` | The same with four options, during a turn with a task list. 50 rows |
| `permission-tasks` | The file-write prompt during a turn with a task list. 50 rows |
| `permission-narrow` | The same in a terminal 60 columns wide, where the question wraps |
| `plan-approval` | Asked for a plan in plan mode. 40 rows |
| `idle-numbered-prompt-echoed` | Sent a prompt that starts `1.`; answered, idle, the prompt still on screen |
| `idle-question-in-reply` | Asked to reply with a question; answered, idle, the question on screen |

Redacted, at the same width so the box borders still line up: the account's
email, the user's name, and the working directory. The last two lines are a
custom status line from the capturing machine's settings. They are left in
because real screens carry them, and the rules have to work regardless.
