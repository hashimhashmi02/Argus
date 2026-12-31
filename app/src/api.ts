// Typed wrappers around the Rust commands in src-tauri/src/commands.rs.
//
// The webview never talks to the engine directly -- only through these. The
// shapes below mirror argus-protocol's JSON exactly (snake_case and all), because
// that is what serde sends. If they drift, the place to look is
// crates/protocol/src/message.rs, which is the source of truth.

import { Channel, invoke } from "@tauri-apps/api/core";

export type Status = "idle" | "working" | "needs_you" | "done";

export interface SessionInfo {
  id: string;
  agent: string;
  status: Status;
  since_ms: number;
  status_for_ms: number;
  rule?: string;
  /**
   * What the person has to do, when the session needs them and neither
   * `y` nor `n` would settle it. The engine refuses both, so do not offer them.
   */
  instead?: string;
  pid?: number;
  exit_code?: number;
  /** Running when a previous engine stopped; its process went with it. */
  lost?: boolean;
  /** Finished, and `resume` would start it again under the same id. */
  resumable?: boolean;
  /** The folder the agent runs in. */
  cwd?: string;
  /** The branch of the git worktree Argus made for it, if any. */
  branch?: string;
  /**
   * How many people are watching this session from somewhere else.
   *
   * This window's own watch is not in the number, so any value above zero
   * means someone who redeemed an invite is looking. Absent means none.
   */
  remote_watchers?: number;
}

export interface ScreenView {
  session: SessionInfo;
  cols: number;
  rows: number;
  cursor_row: number;
  cursor_col: number;
  lines: string[];
}

/**
 * One agent the engine can launch.
 *
 * `available` is absent when every agent can start, which is what an engine
 * that predates per-platform programs always meant — so read a missing value
 * as true, never as false.
 */
export interface AgentInfo {
  id: string;
  display_name: string;
  /** Whether this agent can start on the machine the engine is on. */
  available?: boolean;
}

/**
 * What a watch delivers: the engine's events (argus-protocol's `WatchEvent`),
 * plus `disconnected`, added by the Rust side when the stream stops without
 * the session having ended.
 */
export type WatchMessage =
  | { event: "repaint"; cols: number; rows: number; data: string }
  | { event: "output"; data: string }
  | { event: "ended" }
  | { event: "disconnected" };

/** What a failed command rejects with. `kind` says what the UI should do. */
export interface UiError {
  kind: "not_running" | "rpc" | "other";
  code?: string;
  message: string;
}

export function isUiError(value: unknown): value is UiError {
  return typeof value === "object" && value !== null && "kind" in value && "message" in value;
}

export const api = {
  listSessions: () => invoke<SessionInfo[]>("list_sessions"),
  listAgents: () => invoke<AgentInfo[]>("list_agents"),
  readScreen: (id: string) => invoke<ScreenView>("read_screen", { id }),
  spawn: (agent: string, cwd?: string, worktree?: string) =>
    invoke<SessionInfo>("spawn_session", { agent, cwd, worktree }),
  sendLine: (id: string, text: string) => invoke<void>("send_line", { id, text }),
  sendText: (id: string, text: string) => invoke<void>("send_text", { id, text }),
  sendKey: (id: string, key: string) => invoke<void>("send_key", { id, key }),
  resize: (id: string, cols: number, rows: number) =>
    invoke<void>("resize_session", { id, cols, rows }),
  /** Start a watch; resolves to the number `unwatch` takes. */
  watch: (id: string, onMessage: (message: WatchMessage) => void) => {
    const onEvent = new Channel<WatchMessage>();
    onEvent.onmessage = onMessage;
    return invoke<number>("watch_session", { id, onEvent });
  },
  unwatch: (watch: number) => invoke<void>("unwatch_session", { watch }),
  respond: (id: string, approve: boolean) => invoke<void>("respond", { id, approve }),
  kill: (id: string) => invoke<void>("kill_session", { id }),
  /** Drop a finished session from the list, for good. */
  forget: (id: string) => invoke<void>("forget_session", { id }),
  /** Drop every finished session. Lost ones stay, and are counted in `lost`. */
  forgetFinished: () => invoke<{ forgotten: number; lost: number }>("forget_finished"),
  resume: (id: string) => invoke<SessionInfo>("resume_session", { id }),
  /** Mint a token letting one person watch this session from elsewhere. */
  invite: (id: string) => invoke<string>("invite_session", { id }),
  /** Resolves once the engine answers. `remote` opens a port for invited watchers. */
  startEngine: (remote: boolean) => invoke<void>("start_engine", { remote }),
  stopEngine: () => invoke<void>("stop_engine"),
};
