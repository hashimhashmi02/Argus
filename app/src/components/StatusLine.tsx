import { useEffect, useState } from "react";
import type { AgentInfo, SessionInfo } from "../api";
import { count, finished, flag } from "../format";
import { keepFocus } from "../layout";

/** A question the status line is asking, as tmux's command prompt would. */
export type Prompt =
  | { kind: "send"; id: string }
  | { kind: "kill"; id: string }
  | { kind: "forget"; id: string }
  | { kind: "tidy" }
  | { kind: "stop" }
  | { kind: "start-remote" }
  | { kind: "invite"; id: string; token: string }
  | { kind: "new" };

export interface Message {
  text: string;
  error: boolean;
}

export type Engine = { state: "up" } | { state: "down" } | { state: "error"; message: string };

/** What a hint in the status line runs when clicked: the same as its key. */
export type Command =
  | "zoom"
  | "unzoom"
  | "new"
  | "send"
  | "kill"
  | "forget"
  | "tidy"
  | "resume"
  | "start"
  | "start-remote"
  | "stop"
  | "share"
  | "type"
  | "detach";

interface Props {
  list: SessionInfo[];
  current?: string;
  zoomed?: string;
  engine: Engine;
  agents: AgentInfo[];
  prompt?: Prompt;
  message?: Message;
  /** The keyboard is in the zoomed pane's live terminal. */
  typing: boolean;
  /** The terminal's prefix key was pressed and is waiting for a command. */
  prefix: boolean;
  onSelect: (id: string) => void;
  onCommand: (command: Command) => void;
  onCancel: () => void;
  onConfirm: () => void;
  onSend: (id: string, text: string) => void;
  onSpawn: (agent: string, cwd: string, branch: string) => void;
  onDismiss: () => void;
}

/**
 * The one row at the bottom, in reverse video. Normally it is tmux's status
 * line: the window list with its flags, then the engine and the clock. When
 * there is a question -- send what, kill which, start what -- the whole row
 * becomes that question, in the yellow tmux uses for its prompts.
 */
export function StatusLine(props: Props) {
  const { list, prompt, message } = props;
  const name = (id: string) => {
    const i = list.findIndex((s) => s.id === id);
    return i < 0 ? id : `${i}:${list[i].agent}`;
  };

  if (prompt?.kind === "send") {
    return <SendPrompt target={name(prompt.id)} {...props} id={prompt.id} />;
  }
  if (prompt?.kind === "kill") {
    return (
      <footer className="status is-prompt" role="alertdialog" aria-label="Confirm kill">
        <span className="status-text">
          kill-pane {name(prompt.id)} {prompt.id}? (y/n)
        </span>
        <button type="button" className="answer" onClick={props.onConfirm}>
          y
        </button>
        <button type="button" className="answer" onClick={props.onCancel}>
          n
        </button>
      </footer>
    );
  }
  if (prompt?.kind === "forget") {
    // The one thing it costs, said only when there is something to lose.
    const resumable = list.some((s) => s.id === prompt.id && s.resumable);
    return (
      <footer className="status is-prompt" role="alertdialog" aria-label="Confirm forget">
        <span className="status-text">
          forget {name(prompt.id)} {prompt.id}? {resumable && "it can't be resumed after "}(y/n)
        </span>
        <button type="button" className="answer" onClick={props.onConfirm}>
          y
        </button>
        <button type="button" className="answer" onClick={props.onCancel}>
          n
        </button>
      </footer>
    );
  }
  if (prompt?.kind === "tidy") {
    const over = list.filter(finished);
    const resumable = over.filter((s) => s.resumable).length;
    return (
      <footer className="status is-prompt" role="alertdialog" aria-label="Confirm forget all">
        <span className="status-text">
          forget {count(over.length, "finished session")}?{" "}
          {resumable > 0 && `${resumable} can't be resumed after `}(y/n)
        </span>
        <button type="button" className="answer" onClick={props.onConfirm}>
          y
        </button>
        <button type="button" className="answer" onClick={props.onCancel}>
          n
        </button>
      </footer>
    );
  }
  if (prompt?.kind === "stop") {
    const running = list.filter((s) => s.status !== "done").length;
    const what =
      running === 0
        ? "no sessions are running"
        : `stops ${count(running, "running session")}`;
    return (
      <footer className="status is-prompt" role="alertdialog" aria-label="Confirm stop engine">
        <span className="status-text">kill-server? {what} (y/n)</span>
        <button type="button" className="answer" onClick={props.onConfirm}>
          y
        </button>
        <button type="button" className="answer" onClick={props.onCancel}>
          n
        </button>
      </footer>
    );
  }
  if (prompt?.kind === "start-remote") {
    return (
      <footer className="status is-prompt" role="alertdialog" aria-label="Confirm remote watching">
        <span className="status-text">
          start-server with remote watching? opens port 4433; watching needs an invite (y/n)
        </span>
        <button type="button" className="answer" onClick={props.onConfirm}>
          y
        </button>
        <button type="button" className="answer" onClick={props.onCancel}>
          n
        </button>
      </footer>
    );
  }
  if (prompt?.kind === "invite") {
    return <InvitePrompt {...props} prompt={prompt} />;
  }
  if (prompt?.kind === "new") {
    return <NewPrompt {...props} />;
  }
  if (message) {
    return (
      <footer
        className={`status is-message ${message.error ? "is-error" : ""}`}
        role={message.error ? "alert" : "status"}
        onClick={props.onDismiss}
      >
        <span className="status-text">{message.text}</span>
      </footer>
    );
  }

  return (
    <footer className="status">
      <span className="status-session">[argus]</span>
      <nav className="windows" aria-label="Sessions">
        {list.map((s, i) => (
          <button
            type="button"
            key={s.id}
            className={`window ${s.status === "needs_you" ? "is-bell" : ""}`}
            aria-current={s.id === props.current || undefined}
            onMouseDown={keepFocus}
            onClick={() => props.onSelect(s.id)}
          >
            {i}:{s.agent}
            {s.id === props.current && "*"}
            {s.id === props.zoomed && "Z"}
            {flag(s)}
          </button>
        ))}
      </nav>
      <Hints {...props} />
      <EngineState engine={props.engine} onStop={() => props.onCommand("stop")} />
      <Clock />
    </footer>
  );
}

function Hints({ engine, list, zoomed, current, typing, prefix, onCommand }: Props) {
  const hints: [key: string, label: string, command: Command][] = [];
  const live = list.some((s) => s.id === current && s.status !== "done");
  const dead = list.some((s) => s.id === current && s.status === "done");
  const resumable = list.some((s) => s.id === current && s.resumable);
  if (engine.state === "down") {
    hints.push(["s", "start engine", "start"], ["S", "start with sharing", "start-remote"]);
  } else if (typing) {
    // Every key goes to the agent now, so only the prefix gets out.
    hints.push(["C-b d", "stop typing", "detach"], ["C-b z", "tile", "unzoom"]);
  } else {
    if (zoomed) hints.push(["esc", "tile", "unzoom"]);
    else if (current) hints.push(["enter", "zoom", "zoom"]);
    if (live) hints.push(["i", "type", "type"]);
    if (resumable) hints.push(["r", "resume", "resume"]);
    if (dead) hints.push(["f", "forget", "forget"]);
    hints.push(["c", "new", "new"]);
    if (live) hints.push([":", "send", "send"], ["s", "share", "share"], ["x", "kill", "kill"]);
  }
  return (
    <span className="hints">
      {/* tmux shows nothing for a waiting prefix; here it is said, in the
          colour of a key that wants pressing. */}
      {prefix && <span className="prefix">^B</span>}
      {typing && !prefix && <span className="typing">typing</span>}
      {hints.map(([key, label, command]) => (
        <button
          type="button"
          className="hint"
          key={command}
          onMouseDown={keepFocus}
          onClick={() => onCommand(command)}
        >
          <b>{key}</b> {label}
        </button>
      ))}
    </span>
  );
}

function EngineState({ engine, onStop }: { engine: Engine; onStop: () => void }) {
  if (engine.state === "up") {
    return (
      <button
        type="button"
        className="engine"
        title="Q: stop the engine and every session"
        onMouseDown={keepFocus}
        onClick={onStop}
      >
        engine up
      </button>
    );
  }
  if (engine.state === "down") return <span className="engine is-down">no server</span>;
  // Not "down": the engine answered, or half-answered, and every poll retries.
  return (
    <span className="engine is-down is-error" title={engine.message}>
      engine: {engine.message}, retrying
    </span>
  );
}

/** `14:32 21-Oct-26`, tmux's default right-hand clock. */
function Clock() {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), 5000);
    return () => clearInterval(t);
  }, []);
  const hm = now.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  const month = now.toLocaleString("en", { month: "short" });
  const date = `${String(now.getDate()).padStart(2, "0")}-${month}-${String(now.getFullYear()).slice(2)}`;
  return (
    <time className="clock" dateTime={now.toISOString()}>
      {hm} {date}
    </time>
  );
}

function SendPrompt(props: Props & { id: string; target: string }) {
  const [text, setText] = useState("");
  return (
    <form
      className="status is-prompt"
      onSubmit={(e) => {
        e.preventDefault();
        if (text) props.onSend(props.id, text);
        else props.onCancel();
      }}
    >
      <label className="status-text" htmlFor="send-line">
        send-keys -t {props.target}
      </label>
      <input
        id="send-line"
        className="prompt-input"
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => e.key === "Escape" && props.onCancel()}
        autoFocus
        spellCheck={false}
        autoComplete="off"
      />
      <span className="prompt-hint">enter send line · esc cancel</span>
    </form>
  );
}

/// The minted token, shown for copying and nothing else.
function InvitePrompt(props: Props & { prompt: { id: string; token: string } }) {
  const [copied, setCopied] = useState(false);
  const name = (() => {
    const i = props.list.findIndex((s) => s.id === props.prompt.id);
    return i < 0 ? props.prompt.id : `${i}:${props.list[i].agent}`;
  })();

  return (
    <footer className="status is-prompt" role="alertdialog" aria-label="Invite token">
      <span className="status-text">share {name}</span>
      {/* Read-only rather than plain text: a person needs to select it, and an
          input makes select-all work the way they expect. */}
      <input
        className="prompt-input is-token"
        value={props.prompt.token}
        readOnly
        spellCheck={false}
        onFocus={(e) => {
          e.currentTarget.select();
          // `select` leaves the view at the end of the text. The start is the
          // part a person checks against what they were told.
          e.currentTarget.scrollLeft = 0;
        }}
        // The window's own keys stand aside for whatever is typed in an input, so
        // the way out has to be on the input itself.
        onKeyDown={(e) => e.key === "Escape" && props.onCancel()}
        autoFocus
      />
      <button
        type="button"
        className="answer"
        onMouseDown={keepFocus}
        onClick={() => {
          // The clipboard can be refused, and a button that silently does
          // nothing is worse than one that says so. Either way the text stays
          // selected, so Ctrl+C still works.
          navigator.clipboard
            .writeText(props.prompt.token)
            .then(() => setCopied(true))
            .catch(() => setCopied(false));
        }}
      >
        {copied ? "copied" : "copy"}
      </button>
      <span className="prompt-hint">
        {copied ? "copied · " : ""}one person · one watch · 10 min · esc close
      </span>
    </footer>
  );
}

/**
 * Whether this agent can start here.
 *
 * Absent means yes: an engine that predates per-platform programs could start
 * every agent it listed, so a missing flag has to read as available.
 */
function canStart(agent: AgentInfo): boolean {
  return agent.available !== false;
}

function NewPrompt(props: Props) {
  const { agents } = props;
  // An agent that cannot start here is still shown -- one missing from the
  // list with no explanation sends you looking at your install -- so the
  // cursor starts on one that can, and skips the rest.
  const [at, setAt] = useState(() => Math.max(0, agents.findIndex(canStart)));
  const [cwd, setCwd] = useState("");
  const [branch, setBranch] = useState("");
  const chosen = agents[at];
  const start = () => {
    if (chosen && canStart(chosen)) props.onSpawn(chosen.id, cwd, branch);
  };
  const onKeyDown = (e: React.KeyboardEvent) => {
    // By hand: a form with two text fields and no submit button is not
    // submitted by Enter.
    if (e.key === "Enter") {
      e.preventDefault();
      start();
    }
    if (e.key === "Escape") props.onCancel();
    // Up and Down pick the agent, so the whole prompt works from the keyboard.
    if ((e.key === "ArrowUp" || e.key === "ArrowDown") && agents.some(canStart)) {
      e.preventDefault();
      const by = e.key === "ArrowDown" ? 1 : -1;
      // Steps over the agents that cannot start here rather than landing on
      // one and refusing to go. Bounded by the list's length, and the guard
      // above guarantees there is somewhere to land.
      setAt((i) => {
        let next = i;
        for (let step = 0; step < agents.length; step += 1) {
          next = (next + by + agents.length) % agents.length;
          if (canStart(agents[next])) return next;
        }
        return i;
      });
    }
  };

  return (
    <form
      className="status is-prompt"
      onSubmit={(e) => {
        e.preventDefault();
        start();
      }}
    >
      <span className="status-text">new-window</span>
      <span className="agents" role="radiogroup" aria-label="Agent">
        {agents.length === 0 && <span>no agents loaded</span>}
        {agents.map((a, i) => (
          <button
            type="button"
            role="radio"
            aria-checked={i === at}
            key={a.id}
            className={canStart(a) ? "agent" : "agent is-elsewhere"}
            disabled={!canStart(a)}
            title={canStart(a) ? undefined : "its manifest names no program for this platform"}
            onMouseDown={keepFocus}
            onClick={() => setAt(i)}
          >
            {a.id}
          </button>
        ))}
      </span>
      <label className="status-text" htmlFor="new-cwd">
        -c
      </label>
      <input
        id="new-cwd"
        className="prompt-input"
        value={cwd}
        placeholder="working directory (optional)"
        onChange={(e) => setCwd(e.target.value)}
        onKeyDown={onKeyDown}
        autoFocus
        spellCheck={false}
        autoComplete="off"
      />
      <label className="status-text" htmlFor="new-branch">
        -b
      </label>
      <input
        id="new-branch"
        className="prompt-input"
        value={branch}
        placeholder="worktree branch (optional)"
        onChange={(e) => setBranch(e.target.value)}
        onKeyDown={onKeyDown}
        spellCheck={false}
        autoComplete="off"
      />
      <span className="prompt-hint">up/down agent · tab next · enter start · esc cancel</span>
    </form>
  );
}
