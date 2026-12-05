export interface Attachment {
  kind: string;
  reference: string;
}

export interface Message {
  id: number;
  channel_id: string;
  thread_id: number | null;
  author: string;
  body: string;
  mentions: string[];
  attachments: Attachment[];
  created_at: string;
}

export interface Channel {
  id: string;
  kind: string;
  build_id: string | null;
  pinned_summary: string | null;
  created_at: string;
}

export interface OverviewChannel extends Channel {
  unread_count: number;
  mention_count: number;
  latest_message_id: number;
  attention: boolean;
  attention_reasons: ("escalation" | "merge" | "mention")[];
}

export interface Ticket {
  id: string;
  title: string;
  body: string;
  status: string;
  target_branch: string;
  labels: string[];
  priority: string;
  assignees: string[];
  blocked_by: string[];
  blockers_resolved: boolean;
  unresolved_blockers: string[];
  kind: string;
  parent_id: string | null;
  external_url: string | null;
  source: string;
  created_at: string;
  updated_at: string;
}

export interface Build {
  id: string;
  slug: string;
  ticket_id: string | null;
  target_branch: string;
  branch: string;
  worktree_path: string;
  status: string;
  stage: string;
  summary: string;
  head_sha: string | null;
  verify_receipt_id: string | null;
  verify_sha: string | null;
  verify_status: string;
  blocked_reason: string | null;
  turns_used: number;
  turns_budget: number;
  merge_approved_by: string | null;
  merge_approved_sha: string | null;
  merge_approved_at: string | null;
  pr_url?: string | null;
  pr_number?: number | null;
  pr_state?: string | null;
  pr_head_sha?: string | null;
  created_at: string;
  updated_at: string;
}

export interface BuildTelemetry {
  turn_count: number;
  total_duration_ms: number;
  input_tokens: number | null;
  output_tokens: number | null;
  cached_tokens: number | null;
  total_tokens: number | null;
}

export interface CommandResultRecord {
  cmd: string;
  exit_code: number;
  duration_ms: number;
}

export interface VerifyReceipt {
  id: string;
  build_id: string;
  commit_sha: string;
  tree_sha: string;
  clean: boolean;
  passed: boolean;
  commands: CommandResultRecord[];
  log_path: string;
  created_at: string;
}

export interface SpecialistJob {
  id: string;
  build_id: string;
  role: string;
  thread_id: number | null;
  prompt: string;
  write_access: boolean;
  status: string;
  exit_code: number | null;
  transcript_path: string | null;
  result_summary: string | null;
  created_at: string;
  started_at: string | null;
  ended_at: string | null;
}

export interface TurnUsage {
  input_tokens: number | null;
  output_tokens: number | null;
  cached_tokens: number | null;
  total_tokens: number | null;
}

export interface TurnRun {
  id: string;
  actor: string;
  build_id: string | null;
  runner: string;
  model: string | null;
  started_at: string;
  ended_at: string | null;
  exit_code: number | null;
  duration_ms: number | null;
  transcript_path: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  cached_tokens: number | null;
  total_tokens: number | null;
  /** Runner override scope this turn launched with (null when it used autobuild.toml). */
  override_scope?: string | null;
}

/** Ephemeral Board-backed runner override (ADR 009). */
export interface RunnerOverride {
  scope: string;
  runner: string;
  model: string | null;
  args: string[];
  expires_at: string | null;
  set_by: string;
  reason: string;
  created_at: string;
  source_turn_id: string | null;
  /** null only while a system Director failover row is pending its first fallback launch. */
  activated_at: string | null;
  /** Failover cooldown snapshot; the TTL starts when the first fallback turn launches. */
  pending_ttl_seconds: number | null;
}

/** Active Director fallback hold after a give-up (cooldown timer + hold lease). */
export interface DirectorFallbackHold {
  until: string;
  timer_id: string | null;
}

export interface OverviewResponse {
  repo_root: string;
  repo_name: string;
  base_branch: string;
  director_mode: string;
  builds: Build[];
  build_telemetry: Record<string, BuildTelemetry>;
  tickets: Ticket[];
  channels: OverviewChannel[];
  active_turn_runs: TurnRun[];
  pending_wake_count: number;
  pending_wakes_by_target: Record<string, number>;
  runner_overrides?: RunnerOverride[];
  director_fallback_hold?: DirectorFallbackHold | null;
}

export interface BuildDetailResponse {
  build: Build;
  ticket: Ticket | null;
  channel: Channel | null;
  verify_receipts: VerifyReceipt[];
  specialist_jobs: SpecialistJob[];
  turn_runs: TurnRun[];
}

export interface ChannelMessagesResponse {
  channel: Channel;
  pinned_summary: string | null;
  last_read_message_id: number;
  messages: Message[];
}

export interface AckResponse {
  channel_id: string;
  actor: "user";
  last_read_message_id: number;
  unread_count: number;
}

export type TurnStreamEvent =
  | {
      kind: "init";
      runner: string;
      session_id?: string | null;
      model?: string | null;
    }
  | {
      kind: "thinking";
      text: string;
    }
  | {
      kind: "text";
      text: string;
      delta: boolean;
    }
  | {
      kind: "tool_call";
      name: string;
      call_id?: string | null;
      input?: unknown;
      summary?: string | null;
    }
  | {
      kind: "tool_result";
      name?: string | null;
      call_id?: string | null;
      output?: string | null;
      exit_code?: number | null;
      is_error: boolean;
      duration_ms?: number | null;
    }
  | {
      kind: "usage";
      usage: TurnUsage;
      final_total: boolean;
    }
  | {
      kind: "result";
      status?: string | null;
      text?: string | null;
      duration_ms?: number | null;
      is_error: boolean;
    }
  | {
      kind: "stderr";
      text: string;
    }
  | {
      kind: "raw";
      text: string;
    };

export interface RunDetailResponse {
  turn_run: TurnRun;
  transcript_available: boolean;
  events: TurnStreamEvent[];
  next_offset: number;
  raw_log: string | null;
}

export interface ReceiptDetailResponse {
  receipt: VerifyReceipt;
  log_available: boolean;
  log: string | null;
}

export interface TurnDoneEvent {
  turn_run: TurnRun;
  events_emitted: number;
}

export type BoardUpdateReason =
  | "messages"
  | "builds"
  | "tickets"
  | "channels"
  | "wakes"
  | "jobs"
  | "receipts"
  | "turns"
  | "cursors"
  | "config";

export interface BoardUpdateEvent {
  ts: string;
  reasons: BoardUpdateReason[];
}

export interface StreamErrorEvent {
  error: string;
}

export type ConnectionStatus = "connecting" | "live" | "reconnecting" | "offline";
