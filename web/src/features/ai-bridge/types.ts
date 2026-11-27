/*
Copyright (C) 2023-2026 QuantumNous

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU Affero General Public License as
published by the Free Software Foundation, either version 3 of the
License, or (at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
GNU Affero General Public License for more details.

You should have received a copy of the GNU Affero General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>.

For commercial licensing, please contact support@quantumnous.com
*/
export type AiBridgeTab =
  | 'overview'
  | 'tools'
  | 'cooldowns'
  | 'access'
  | 'config'
  | 'logs'

export type AiBridgeToolCompatMode =
  | 'auto'
  | 'passthrough'
  | 'flatten'
  | 'function_wrap'
  | 'xml_bridge'

export interface AiBridgeLearnedToolMode {
  id: string
  key_scope: string
  key_masked: string
  model: string
  mode: string
  source: string
  detail: string
  updated_at_ms: number
}

export interface AiBridgeToolCallPreview {
  type: string
  name: string
  call_id: string
  payload_preview: string
}

export interface AiBridgeToolCompatRecordSummary {
  id: number
  kind: 'proxy' | 'probe' | 'debug' | string
  timestamp_ms: number
  key_masked: string
  key_fingerprint: string
  model: string
  mode_used: string
  stream: boolean
  upstream_status: number
  latency_ms: number
  tool_names: string[]
  tool_calls_count: number
  tool_calls_preview: AiBridgeToolCallPreview[]
  assistant_preview: string
  session_wakeup: boolean
  stream_retry: boolean
  ok: boolean
  error: string
}

export interface AiBridgeToolCompatRecordDetail {
  summary: AiBridgeToolCompatRecordSummary
  request_headers: Record<string, unknown>
  client_request: unknown
  upstream_request: unknown
  upstream_raw: string
  bridged_response: unknown
  tool_calls: Record<string, unknown>[]
  assistant_text: string
}

export interface AiBridgeToolCompatSnapshot {
  enabled: boolean
  configured_mode: string
  async_scan_enabled: boolean
  session_wakeup_enabled: boolean
  stream_sniff_ms: number
  eligible_requests: number
  bridged_requests: number
  restored_tool_calls: number
  stream_retries: number
  nonstream_retries: number
  session_wakeups: number
  async_scans: number
  learned_modes_total: number
  learned_modes: AiBridgeLearnedToolMode[]
  recent_records: AiBridgeToolCompatRecordSummary[]
}

export interface AiBridgeToolProbeStage {
  stage: number
  mode_tested: string
  upstream_status: number
  latency_ms: number
  called_tool: boolean
  denied_tool: boolean
  note: string
}

export interface AiBridgeToolProbeRequest {
  api_key: string
  model: string
  action?: 'probe' | 'debug'
  mode?: AiBridgeToolCompatMode
  tool_kind?: 'custom' | 'function'
  command?: string
  mock_tool_output?: string
  run_turn2?: boolean
  save_learned_mode?: boolean
}

export interface AiBridgeToolProbeResponse {
  ok: boolean
  action: string
  model: string
  recommended_mode: string
  learned_saved: boolean
  record_id: number
  latency_ms: number
  stages: AiBridgeToolProbeStage[]
  tool_calls: Record<string, unknown>[]
  assistant_text: string
  turn2_assistant_text: string | null
  detail: string
}

/** `GET /ai-bridge/api/me` payload. */
export interface AiBridgeIdentity {
  id: number
  username: string
  role: number
  csrf_token: string
}

export interface AiBridgeConcurrency {
  active: number
  tracked_keys: number
}

export interface AiBridgeRetryCooldown {
  id: string
  fingerprint: string
  remaining_secs: number
  reason: string
}

export interface AiBridgeRetryCooldowns {
  total: number
  truncated: boolean
  entries: AiBridgeRetryCooldown[]
}

export interface AiBridgeAuthCooldown {
  id: string
  scope: string
  identifier: string
  remaining_secs: number
  status: number
  reason: string
}

export interface AiBridgeAuthCooldowns {
  total: number
  truncated: boolean
  cooldowns: AiBridgeAuthCooldown[]
}

export interface AiBridgeKeyEntry {
  id: string
  masked: string
  fingerprint: string
}

export interface AiBridgeBlacklist {
  total_api_keys: number
  total_client_ips: number
  api_keys_truncated: boolean
  client_ips_truncated: boolean
  api_keys: AiBridgeKeyEntry[]
  client_ips: string[]
}

export interface AiBridgeWhitelist {
  total_api_keys: number
  api_keys_truncated: boolean
  api_keys: AiBridgeKeyEntry[]
}

export type AiBridgeEventLevel = 'info' | 'warn' | 'error'

export type AiBridgeEventName =
  | 'request'
  | 'upstream_retry'
  | 'admin_mutation'
  | 'config_reload'

export interface AiBridgeEvent {
  id: number
  timestamp_ms: number
  level: AiBridgeEventLevel | string
  event: AiBridgeEventName | string
  fields: Record<string, unknown>
}

export interface AiBridgeObservability {
  requests_total: number
  responses_2xx: number
  responses_4xx: number
  responses_5xx: number
  upstream_retries: number
  admin_mutations: number
  reload_successes: number
  reload_failures: number
  event_capacity: number
  events: AiBridgeEvent[]
}

export interface AiBridgeSnapshot {
  generated_at_ms: number
  uptime_secs: number
  concurrency: AiBridgeConcurrency
  retry_cooldowns: AiBridgeRetryCooldowns
  auth_cooldowns: AiBridgeAuthCooldowns
  blacklist: AiBridgeBlacklist
  whitelist: AiBridgeWhitelist
  observability: AiBridgeObservability
  tool_compat?: AiBridgeToolCompatSnapshot
}

export type AiBridgeConfigFieldKind =
  | 'text'
  | 'number'
  | 'boolean'
  | 'select'
  | 'json'

export interface AiBridgeConfigField {
  key: string
  /** Server-side Chinese label; the console renders its own i18n label. */
  label: string
  /** Server-side Chinese group; the console renders its own i18n group. */
  group: string
  kind: AiBridgeConfigFieldKind | string
  value: string
  overridden: boolean
  min: number | null
  max: number | null
  options: string[]
}

export interface AiBridgePolicies {
  cyber_policy_ban_enabled: boolean
  auth_failure_cooldown_enabled: boolean
  auth_failure_policy: string
  upstream_error_cooldown_enabled: boolean
  upstream_502_cooldown_enabled: boolean
  stream_event_stall_retry_enabled: boolean
  responses_tool_compat_enabled?: boolean
}

export interface AiBridgeOverrideFile {
  path: string
  exists: boolean
  writable: boolean
  overridden_fields: number
  issue: string | null
}

export interface AiBridgeFileDiagnostic {
  kind: string
  status: string
  path: string
  exists: boolean
  readable: boolean
  size_bytes: number | null
  modified_at_ms: number | null
  cached_entries: number
  issue: string | null
}

export interface AiBridgeControl {
  generated_at_ms: number
  override_file: AiBridgeOverrideFile
  fields: AiBridgeConfigField[]
  policies: AiBridgePolicies
  files: AiBridgeFileDiagnostic[]
}

export type AiBridgeCooldownKind = 'auth_api_key' | 'auth_client_ip' | 'retry'

export type AiBridgeListKind =
  | 'blacklist_key'
  | 'blacklist_ip'
  | 'whitelist_key'

export interface AiBridgeMutationResult {
  ok: boolean
  result: string
}

export interface AiBridgeListMutationResult {
  ok: boolean
  result: 'created' | 'updated' | 'deleted'
}
