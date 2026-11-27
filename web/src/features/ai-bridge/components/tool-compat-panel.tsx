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
import {
  Activity,
  Eye,
  FlaskConical,
  Radar,
  RefreshCw,
  Sparkles,
  Wrench,
} from 'lucide-react'
import { useState } from 'react'
import { useTranslation } from 'react-i18next'

import { ConfirmDialog } from '@/components/confirm-dialog'
import { StaticDataTable } from '@/components/data-table'
import { LoadingState } from '@/components/loading-state'
import { StatusBadge, type StatusVariant } from '@/components/status-badge'
import { TruncatedText } from '@/components/truncated-text'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { TitledCard } from '@/components/ui/titled-card'
import { toIntlLocale } from '@/i18n/languages'
import { formatNumber, formatTimestampToDate } from '@/lib/format'

import {
  AI_BRIDGE_TOOL_MODE_LABEL_KEYS,
  AI_BRIDGE_TOOL_SOURCE_LABEL_KEYS,
} from '../constants'
import {
  useAiBridgeToolCompatRecord,
  useClearAiBridgeToolModes,
  useRunAiBridgeToolProbe,
  useUpsertAiBridgeToolMode,
} from '../hooks/use-ai-bridge-console'
import type {
  AiBridgeLearnedToolMode,
  AiBridgeSnapshot,
  AiBridgeToolCompatMode,
  AiBridgeToolCompatRecordSummary,
  AiBridgeToolCompatSnapshot,
  AiBridgeToolProbeResponse,
} from '../types'
import { AiBridgeStatCard } from './stat-card'

const DEFAULT_TOOL_COMPAT: AiBridgeToolCompatSnapshot = {
  enabled: true,
  configured_mode: 'auto',
  async_scan_enabled: true,
  session_wakeup_enabled: true,
  stream_sniff_ms: 1_200,
  eligible_requests: 0,
  bridged_requests: 0,
  restored_tool_calls: 0,
  stream_retries: 0,
  nonstream_retries: 0,
  session_wakeups: 0,
  async_scans: 0,
  learned_modes_total: 0,
  learned_modes: [],
  recent_records: [],
}

const NON_TEXT_MODEL_TOKENS = [
  'image',
  'dall-e',
  'audio',
  'realtime',
  'transcribe',
  'whisper',
  'tts',
  'embedding',
  'moderation',
  '-search',
  'search-preview',
  'instruct',
]

function isEligibleGptTextModel(model: string): boolean {
  const normalized = model.trim().toLowerCase()
  if (!normalized.startsWith('gpt-') || normalized.length <= 4) {
    return false
  }
  return !NON_TEXT_MODEL_TOKENS.some((token) => normalized.includes(token))
}

function modeVariant(mode: string): StatusVariant {
  if (mode === 'passthrough') return 'success'
  if (mode === 'flatten' || mode === 'function_wrap') return 'info'
  if (mode === 'xml_bridge') return 'warning'
  return 'neutral'
}

function prettyJson(value: unknown): string {
  if (value == null) return ''
  try {
    return JSON.stringify(value, null, 2)
  } catch {
    return String(value)
  }
}

interface ToolCompatPanelProps {
  snapshot: AiBridgeSnapshot
  csrfToken: string
}

export function ToolCompatPanel(props: ToolCompatPanelProps) {
  const { t, i18n } = useTranslation()
  const locale = toIntlLocale(i18n.resolvedLanguage || i18n.language)
  const compat = props.snapshot.tool_compat ?? DEFAULT_TOOL_COMPAT

  const runProbe = useRunAiBridgeToolProbe()
  const upsertMode = useUpsertAiBridgeToolMode()
  const clearModes = useClearAiBridgeToolModes()

  const [probeKey, setProbeKey] = useState('')
  const [probeModel, setProbeModel] = useState('gpt-5.4')
  const [probeAction, setProbeAction] = useState<'probe' | 'debug'>('probe')
  const [debugMode, setDebugMode] = useState<AiBridgeToolCompatMode>('auto')
  const [toolKind, setToolKind] = useState<'custom' | 'function'>('custom')
  const [command, setCommand] = useState('echo AIBRIDGE_EXEC_OK')
  const [runTurn2, setRunTurn2] = useState(true)
  const [probeErrorKey, setProbeErrorKey] = useState<string | null>(null)
  const [lastProbeResult, setLastProbeResult] =
    useState<AiBridgeToolProbeResponse | null>(null)

  const [ruleScope, setRuleScope] = useState('*')
  const [ruleModel, setRuleModel] = useState('')
  const [ruleMode, setRuleMode] = useState<string>('xml_bridge')
  const [ruleErrorKey, setRuleErrorKey] = useState<string | null>(null)
  const [confirmClearAll, setConfirmClearAll] = useState(false)

  const [selectedRecordId, setSelectedRecordId] = useState<number | null>(null)
  const recordDetailQuery = useAiBridgeToolCompatRecord(selectedRecordId)

  const modeLabel = (mode: string) =>
    t(AI_BRIDGE_TOOL_MODE_LABEL_KEYS[mode] ?? mode)
  const sourceLabel = (source: string) =>
    t(AI_BRIDGE_TOOL_SOURCE_LABEL_KEYS[source] ?? source)

  const handleRunProbe = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const trimmedKey = probeKey.trim()
    const trimmedModel = probeModel.trim()
    if (!trimmedKey) {
      setProbeErrorKey('Enter a Bearer API Key to probe the upstream model.')
      return
    }
    if (!isEligibleGptTextModel(trimmedModel)) {
      setProbeErrorKey('Enter a GPT text model starting with gpt-.')
      return
    }
    setProbeErrorKey(null)
    runProbe.mutate(
      {
        csrfToken: props.csrfToken,
        payload: {
          api_key: trimmedKey,
          model: trimmedModel,
          action: probeAction,
          mode: probeAction === 'debug' ? debugMode : undefined,
          tool_kind: probeAction === 'debug' ? toolKind : undefined,
          command: command.trim() || 'echo AIBRIDGE_EXEC_OK',
          run_turn2: probeAction === 'debug' ? runTurn2 : undefined,
          save_learned_mode: probeAction === 'probe',
        },
      },
      {
        onSuccess: (res) => {
          setLastProbeResult(res)
        },
      }
    )
  }

  const handlePinMode = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    const scope = ruleScope.trim() || '*'
    const model = ruleModel.trim()
    if (!isEligibleGptTextModel(model)) {
      setRuleErrorKey('Enter a GPT text model starting with gpt-.')
      return
    }
    if (scope !== '*' && !/^[0-9a-fA-F]{16}([0-9a-fA-F]{48})?$/.test(scope)) {
      setRuleErrorKey(
        'Enter * for all keys or a 16/64-character hex fingerprint.'
      )
      return
    }
    setRuleErrorKey(null)
    upsertMode.mutate(
      {
        csrfToken: props.csrfToken,
        key_scope: scope,
        model,
        mode: ruleMode,
      },
      {
        onSuccess: () => {
          setRuleModel('')
        },
      }
    )
  }

  const cards = [
    {
      label: t('Eligible GPT /responses'),
      value: formatNumber(compat.eligible_requests, locale),
      icon: Activity,
    },
    {
      label: t('Restored tool calls'),
      value: formatNumber(compat.restored_tool_calls, locale),
      icon: Wrench,
    },
    {
      label: t('Stream buffer recoveries'),
      value: formatNumber(compat.stream_retries, locale),
      icon: RefreshCw,
    },
    {
      label: t('Session wakeups'),
      value: formatNumber(compat.session_wakeups, locale),
      icon: Sparkles,
    },
    {
      label: t('Async scans'),
      value: formatNumber(compat.async_scans, locale),
      icon: Radar,
    },
  ]

  const actionOptions = [
    { value: 'probe', label: t('4-stage auto probe') },
    { value: 'debug', label: t('2-turn white-box debug') },
  ]

  const debugModeOptions = [
    { value: 'auto', label: modeLabel('auto') },
    { value: 'passthrough', label: modeLabel('passthrough') },
    { value: 'flatten', label: modeLabel('flatten') },
    { value: 'function_wrap', label: modeLabel('function_wrap') },
    { value: 'xml_bridge', label: modeLabel('xml_bridge') },
  ]

  const pinModeOptions = [
    { value: 'xml_bridge', label: modeLabel('xml_bridge') },
    { value: 'function_wrap', label: modeLabel('function_wrap') },
    { value: 'flatten', label: modeLabel('flatten') },
    { value: 'passthrough', label: modeLabel('passthrough') },
  ]

  const toolKindOptions = [
    { value: 'custom', label: t('Codex custom freeform (exec)') },
    { value: 'function', label: t('Standard JSON function (exec_command)') },
  ]

  return (
    <div className='space-y-6'>
      <div className='bg-muted/30 flex flex-wrap items-center justify-between gap-3 rounded-xl border p-4'>
        <div className='space-y-1'>
          <p className='text-sm font-medium'>
            {t('Strictly scoped to POST /v1/responses + gpt-* text models')}
          </p>
          <p className='text-muted-foreground text-xs'>
            {t(
              'Asynchronous tool scanning, streaming lookahead interception, automatic XML/function bridging, and Codex session wakeup never touch /v1/chat/completions, image/audio/tts models, or non-GPT models.'
            )}
          </p>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          <StatusBadge
            label={compat.enabled ? t('Enabled') : t('Disabled')}
            variant={compat.enabled ? 'success' : 'neutral'}
            copyable={false}
          />
          <StatusBadge
            label={modeLabel(compat.configured_mode)}
            variant='info'
            copyable={false}
          />
          <StatusBadge
            label={t('Async scan: {{state}}', {
              state: compat.async_scan_enabled ? t('Enabled') : t('Disabled'),
            })}
            variant={compat.async_scan_enabled ? 'success' : 'neutral'}
            copyable={false}
          />
          <StatusBadge
            label={t('Session wakeup: {{state}}', {
              state: compat.session_wakeup_enabled
                ? t('Enabled')
                : t('Disabled'),
            })}
            variant={compat.session_wakeup_enabled ? 'success' : 'neutral'}
            copyable={false}
          />
          <StatusBadge
            label={t('Lookahead: {{ms}}ms', { ms: compat.stream_sniff_ms })}
            variant='neutral'
            copyable={false}
          />
        </div>
      </div>

      <div className='grid gap-4 sm:grid-cols-2 lg:grid-cols-5'>
        {cards.map((card) => (
          <AiBridgeStatCard
            key={card.label}
            label={card.label}
            value={card.value}
            icon={card.icon}
          />
        ))}
      </div>

      <TitledCard
        title={t('White-box Tool Probe & Roundtrip Debugger')}
        description={t(
          'Test upstream GPT /v1/responses tool support with streaming early-abort detection or inspect a full 2-turn tool call roundtrip.'
        )}
        icon={<FlaskConical />}
        iconTone='chart-1'
      >
        <div className='space-y-4'>
          <form className='space-y-4' onSubmit={handleRunProbe}>
            <div className='grid gap-4 md:grid-cols-3'>
              <div className='space-y-1.5'>
                <Label htmlFor='ai-bridge-probe-key'>
                  {t('Probe API Key')}
                </Label>
                <Input
                  id='ai-bridge-probe-key'
                  type='password'
                  autoComplete='off'
                  value={probeKey}
                  placeholder={t('Bearer API Key (sk-..., never stored)')}
                  onChange={(e) => setProbeKey(e.target.value)}
                />
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='ai-bridge-probe-model'>
                  {t('GPT text model')}
                </Label>
                <Input
                  id='ai-bridge-probe-model'
                  value={probeModel}
                  placeholder='gpt-5.4'
                  onChange={(e) => setProbeModel(e.target.value)}
                />
              </div>
              <div className='space-y-1.5'>
                <Label>{t('Probe action')}</Label>
                <Select
                  items={actionOptions}
                  value={probeAction}
                  onValueChange={(val) => {
                    if (val === 'probe' || val === 'debug') setProbeAction(val)
                  }}
                >
                  <SelectTrigger
                    className='w-full'
                    aria-label={t('Probe action')}
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    {actionOptions.map((item) => (
                      <SelectItem key={item.value} value={item.value}>
                        {item.label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </div>

            {probeAction === 'debug' && (
              <div className='grid gap-4 md:grid-cols-3'>
                <div className='space-y-1.5'>
                  <Label>{t('Bridge mode')}</Label>
                  <Select
                    items={debugModeOptions}
                    value={debugMode}
                    onValueChange={(val) => {
                      if (val) setDebugMode(val as AiBridgeToolCompatMode)
                    }}
                  >
                    <SelectTrigger
                      className='w-full'
                      aria-label={t('Bridge mode')}
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent alignItemWithTrigger={false}>
                      {debugModeOptions.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className='space-y-1.5'>
                  <Label>{t('Tool schema')}</Label>
                  <Select
                    items={toolKindOptions}
                    value={toolKind}
                    onValueChange={(val) => {
                      if (val === 'custom' || val === 'function') {
                        setToolKind(val)
                      }
                    }}
                  >
                    <SelectTrigger
                      className='w-full'
                      aria-label={t('Tool schema')}
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent alignItemWithTrigger={false}>
                      {toolKindOptions.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='ai-bridge-probe-cmd'>
                    {t('Shell command')}
                  </Label>
                  <Input
                    id='ai-bridge-probe-cmd'
                    className='font-mono text-xs'
                    value={command}
                    onChange={(e) => setCommand(e.target.value)}
                  />
                </div>
              </div>
            )}

            <div className='flex flex-wrap items-center justify-between gap-3'>
              {probeAction === 'debug' ? (
                <div className='flex items-center gap-2'>
                  <Switch
                    id='ai-bridge-probe-turn2'
                    checked={runTurn2}
                    onCheckedChange={setRunTurn2}
                  />
                  <Label htmlFor='ai-bridge-probe-turn2' className='text-xs'>
                    {t('Run 2nd turn with mock output')}
                  </Label>
                </div>
              ) : (
                <div />
              )}
              <Button type='submit' disabled={runProbe.isPending}>
                {(() => {
                  if (runProbe.isPending) return t('Running...')
                  if (probeAction === 'probe') return t('Run tool probe')
                  return t('Run debug call')
                })()}
              </Button>
            </div>
          </form>

          {probeErrorKey && (
            <p className='text-destructive text-xs' role='alert'>
              {t(probeErrorKey)}
            </p>
          )}

          {lastProbeResult && (
            <div className='bg-muted/20 space-y-3 rounded-lg border p-4'>
              <div className='flex flex-wrap items-center justify-between gap-2'>
                <div className='flex flex-wrap items-center gap-2'>
                  <StatusBadge
                    label={
                      lastProbeResult.ok
                        ? t('Tool call verified')
                        : t('Tool call unavailable')
                    }
                    variant={lastProbeResult.ok ? 'success' : 'danger'}
                    copyable={false}
                  />
                  <StatusBadge
                    label={t('Recommended: {{mode}}', {
                      mode: modeLabel(lastProbeResult.recommended_mode),
                    })}
                    variant={modeVariant(lastProbeResult.recommended_mode)}
                    copyable={false}
                  />
                  <span className='text-muted-foreground font-mono text-xs tabular-nums'>
                    {lastProbeResult.model} · {lastProbeResult.latency_ms}ms
                  </span>
                </div>
                <Button
                  type='button'
                  variant='outline'
                  size='sm'
                  onClick={() => setSelectedRecordId(lastProbeResult.record_id)}
                >
                  <Eye className='mr-1.5 size-3.5' />
                  {t('Inspect full payload')}
                </Button>
              </div>

              <p className='text-xs'>{lastProbeResult.detail}</p>

              {lastProbeResult.stages.length > 0 && (
                <div className='space-y-1.5'>
                  {lastProbeResult.stages.map((st) => (
                    <div
                      key={`${st.stage}-${st.mode_tested}`}
                      className='bg-background flex flex-wrap items-center justify-between gap-2 rounded border px-2.5 py-1.5 text-xs'
                    >
                      <div className='flex items-center gap-2'>
                        <span className='font-medium'>
                          {t('Stage {{stage}}', { stage: st.stage })}
                        </span>
                        <span className='font-mono'>
                          {modeLabel(st.mode_tested)}
                        </span>
                        <span className='text-muted-foreground tabular-nums'>
                          HTTP {st.upstream_status} · {st.latency_ms}ms
                        </span>
                      </div>
                      <span className='text-muted-foreground'>{st.note}</span>
                    </div>
                  ))}
                </div>
              )}

              {lastProbeResult.tool_calls.length > 0 && (
                <pre className='bg-background max-h-40 overflow-auto rounded border p-2.5 font-mono text-xs'>
                  {prettyJson(lastProbeResult.tool_calls)}
                </pre>
              )}

              {lastProbeResult.turn2_assistant_text && (
                <div className='bg-background rounded border p-2.5 text-xs'>
                  <span className='font-medium'>
                    {t('Turn 2 assistant response:')}{' '}
                  </span>
                  <span>{lastProbeResult.turn2_assistant_text}</span>
                </div>
              )}
            </div>
          )}
        </div>
      </TitledCard>

      <TitledCard
        title={t('Learned & Pinned Model Modes')}
        description={t(
          'Cached per (API Key fingerprint, gpt-* model) or wildcard * across all keys. Manual overrides are never overwritten by auto-learning.'
        )}
        icon={<Wrench />}
        iconTone='chart-2'
      >
        <div className='space-y-4'>
          <div className='flex flex-wrap items-end justify-between gap-3'>
            <form
              className='flex flex-1 flex-wrap items-end gap-2'
              onSubmit={handlePinMode}
            >
              <div className='space-y-1'>
                <Label htmlFor='ai-bridge-rule-scope' className='text-xs'>
                  {t('Key scope (* or 16-hex fingerprint)')}
                </Label>
                <Input
                  id='ai-bridge-rule-scope'
                  className='w-48 font-mono text-xs'
                  value={ruleScope}
                  onChange={(e) => setRuleScope(e.target.value)}
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-bridge-rule-model' className='text-xs'>
                  {t('GPT text model')}
                </Label>
                <Input
                  id='ai-bridge-rule-model'
                  className='w-48 font-mono text-xs'
                  placeholder='gpt-5.4'
                  value={ruleModel}
                  onChange={(e) => setRuleModel(e.target.value)}
                />
              </div>
              <div className='space-y-1'>
                <Label className='text-xs'>{t('Bridge mode')}</Label>
                <Select
                  items={pinModeOptions}
                  value={ruleMode}
                  onValueChange={(val) => {
                    if (val) setRuleMode(val)
                  }}
                >
                  <SelectTrigger
                    className='w-56'
                    aria-label={t('Pin bridge mode')}
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    {pinModeOptions.map((opt) => (
                      <SelectItem key={opt.value} value={opt.value}>
                        {opt.label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <Button type='submit' disabled={upsertMode.isPending}>
                {t('Pin mode')}
              </Button>
            </form>

            {compat.learned_modes.length > 0 && (
              <Button
                type='button'
                variant='outline'
                disabled={clearModes.isPending}
                onClick={() => setConfirmClearAll(true)}
              >
                {t('Clear all')}
              </Button>
            )}
          </div>

          {ruleErrorKey && (
            <p className='text-destructive text-xs' role='alert'>
              {t(ruleErrorKey)}
            </p>
          )}

          <StaticDataTable<AiBridgeLearnedToolMode>
            columns={[
              {
                id: 'model',
                header: t('Model'),
                cell: (entry) => (
                  <span className='font-mono text-xs font-medium'>
                    {entry.model}
                  </span>
                ),
              },
              {
                id: 'scope',
                header: t('API Key'),
                cell: (entry) => (
                  <span className='font-mono text-xs'>
                    {entry.key_scope === '*'
                      ? t('All API Keys (*)')
                      : entry.key_masked}
                  </span>
                ),
              },
              {
                id: 'mode',
                header: t('Bridge mode'),
                cell: (entry) => (
                  <StatusBadge
                    label={modeLabel(entry.mode)}
                    variant={modeVariant(entry.mode)}
                    copyable={false}
                  />
                ),
              },
              {
                id: 'source',
                header: t('Source'),
                cell: (entry) => (
                  <span className='text-xs'>{sourceLabel(entry.source)}</span>
                ),
              },
              {
                id: 'detail',
                header: t('Details'),
                cell: (entry) => (
                  <TruncatedText
                    text={entry.detail}
                    maxWidth='max-w-[280px]'
                    className='text-xs'
                  />
                ),
              },
              {
                id: 'updated',
                header: t('Time'),
                className: 'whitespace-nowrap',
                cell: (entry) => (
                  <span className='text-xs tabular-nums'>
                    {formatTimestampToDate(entry.updated_at_ms, 'milliseconds')}
                  </span>
                ),
              },
              {
                id: 'actions',
                header: t('Actions'),
                cell: (entry) => (
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    disabled={clearModes.isPending}
                    onClick={() =>
                      clearModes.mutate({
                        csrfToken: props.csrfToken,
                        id: entry.id,
                      })
                    }
                  >
                    {t('Reset')}
                  </Button>
                ),
              },
            ]}
            data={compat.learned_modes}
            getRowKey={(entry) => entry.id}
            emptyContent={t('No learned or pinned tool modes yet')}
          />
        </div>
      </TitledCard>

      <TitledCard
        title={t('Recent /v1/responses Tool Bridge Records')}
        description={t(
          'Sanitized ring buffer of recent proxy tool calls, background scans, and manual probes (Authorization headers are redacted).'
        )}
        icon={<Activity />}
        iconTone='chart-3'
      >
        <StaticDataTable<AiBridgeToolCompatRecordSummary>
          columns={[
            {
              id: 'time',
              header: t('Time'),
              className: 'whitespace-nowrap',
              cell: (rec) => (
                <span className='text-xs tabular-nums'>
                  {formatTimestampToDate(rec.timestamp_ms, 'milliseconds')}
                </span>
              ),
            },
            {
              id: 'kind',
              header: t('Source'),
              cell: (rec) => {
                let label = t('Proxy')
                if (rec.kind === 'probe') {
                  label = t('Probe')
                } else if (rec.kind === 'debug') {
                  label = t('Debug')
                }
                return (
                  <StatusBadge
                    label={label}
                    variant={rec.kind === 'proxy' ? 'neutral' : 'info'}
                    copyable={false}
                  />
                )
              },
            },
            {
              id: 'model',
              header: t('Model'),
              cell: (rec) => (
                <div className='space-y-0.5'>
                  <div className='font-mono text-xs font-medium'>
                    {rec.model}
                  </div>
                  <div className='text-muted-foreground font-mono text-[11px]'>
                    {rec.key_masked}
                  </div>
                </div>
              ),
            },
            {
              id: 'mode',
              header: t('Bridge mode'),
              cell: (rec) => (
                <div className='flex flex-wrap items-center gap-1'>
                  <StatusBadge
                    label={modeLabel(rec.mode_used)}
                    variant={modeVariant(rec.mode_used)}
                    copyable={false}
                  />
                  <StatusBadge
                    label={rec.stream ? t('Stream') : t('JSON')}
                    variant='neutral'
                    copyable={false}
                  />
                  {rec.session_wakeup && (
                    <StatusBadge
                      label={t('Wakeup')}
                      variant='info'
                      copyable={false}
                    />
                  )}
                  {rec.stream_retry && (
                    <StatusBadge
                      label={t('Recovered')}
                      variant='warning'
                      copyable={false}
                    />
                  )}
                </div>
              ),
            },
            {
              id: 'result',
              header: t('Details'),
              cell: (rec) => {
                const summaryText =
                  rec.tool_calls_count > 0
                    ? `${t('{{count}} tool call(s)', { count: rec.tool_calls_count })}: ${rec.tool_calls_preview
                        .map((tc) => `${tc.name}(${tc.payload_preview})`)
                        .join(', ')}`
                    : rec.error || rec.assistant_preview || '-'
                return (
                  <div className='space-y-0.5'>
                    <div className='flex items-center gap-2 text-xs tabular-nums'>
                      <StatusBadge
                        label={`HTTP ${rec.upstream_status}`}
                        variant={rec.ok ? 'success' : 'danger'}
                        copyable={false}
                      />
                      <span className='text-muted-foreground'>
                        {rec.latency_ms}ms
                      </span>
                    </div>
                    <TruncatedText
                      text={summaryText}
                      maxWidth='max-w-[340px]'
                      className='font-mono text-xs'
                    />
                  </div>
                )
              },
            },
            {
              id: 'inspect',
              header: t('Actions'),
              cell: (rec) => (
                <Button
                  type='button'
                  variant='outline'
                  size='sm'
                  onClick={() => setSelectedRecordId(rec.id)}
                >
                  <Eye className='mr-1.5 size-3.5' />
                  {t('Inspect payload')}
                </Button>
              ),
            },
          ]}
          data={compat.recent_records}
          getRowKey={(rec) => rec.id}
          emptyContent={t('No tool compatibility records yet')}
        />
      </TitledCard>
      <ConfirmDialog
        open={confirmClearAll}
        onOpenChange={setConfirmClearAll}
        title={t('Clear all learned tool modes?')}
        desc={t(
          'Subsequent /v1/responses GPT requests will re-detect compatibility automatically.'
        )}
        confirmText={t('Clear all')}
        destructive
        isLoading={clearModes.isPending}
        handleConfirm={() => {
          clearModes.mutate(
            { csrfToken: props.csrfToken },
            { onSuccess: () => setConfirmClearAll(false) }
          )
        }}
      />
      <Dialog
        open={selectedRecordId != null}
        onOpenChange={(open) => {
          if (!open) setSelectedRecordId(null)
        }}
      >
        <DialogContent className='sm:max-w-4xl'>
          <DialogHeader>
            <DialogTitle>{t('Full Request & Bridged Payload')}</DialogTitle>
            <DialogDescription>
              {t(
                'Authorization and credential headers are redacted as [REDACTED].'
              )}
            </DialogDescription>
          </DialogHeader>

          {recordDetailQuery.isPending && <LoadingState />}
          {!recordDetailQuery.isPending && recordDetailQuery.data && (
            <div className='max-h-[70dvh] space-y-4 overflow-y-auto pr-1 text-xs'>
              <div className='flex flex-wrap items-center gap-2'>
                <span className='font-mono font-semibold'>
                  #{recordDetailQuery.data.summary.id} ·{' '}
                  {recordDetailQuery.data.summary.model}
                </span>
                <StatusBadge
                  label={modeLabel(recordDetailQuery.data.summary.mode_used)}
                  variant={modeVariant(
                    recordDetailQuery.data.summary.mode_used
                  )}
                  copyable={false}
                />
                <span className='text-muted-foreground tabular-nums'>
                  HTTP {recordDetailQuery.data.summary.upstream_status} ·{' '}
                  {recordDetailQuery.data.summary.latency_ms}ms
                </span>
              </div>

              <div className='space-y-1'>
                <p className='font-medium'>
                  {t('Client Request Body (Inbound /v1/responses)')}
                </p>
                <pre className='bg-muted/40 max-h-56 overflow-auto rounded-lg border p-3 font-mono text-[11px]'>
                  {prettyJson(recordDetailQuery.data.client_request)}
                </pre>
              </div>

              <div className='space-y-1'>
                <p className='font-medium'>
                  {t('Upstream Request Body (After Tool Bridge Modulation)')}
                </p>
                <pre className='bg-muted/40 max-h-56 overflow-auto rounded-lg border p-3 font-mono text-[11px]'>
                  {prettyJson(recordDetailQuery.data.upstream_request)}
                </pre>
              </div>

              {recordDetailQuery.data.tool_calls.length > 0 && (
                <div className='space-y-1'>
                  <p className='font-medium'>{t('Extracted Tool Calls')}</p>
                  <pre className='bg-muted/40 max-h-44 overflow-auto rounded-lg border p-3 font-mono text-[11px]'>
                    {prettyJson(recordDetailQuery.data.tool_calls)}
                  </pre>
                </div>
              )}

              <div className='space-y-1'>
                <p className='font-medium'>
                  {t('Raw Upstream Payload / SSE Stream')}
                </p>
                <pre className='bg-muted/40 max-h-56 overflow-auto rounded-lg border p-3 font-mono text-[11px] whitespace-pre-wrap'>
                  {recordDetailQuery.data.upstream_raw || '-'}
                </pre>
              </div>

              <div className='space-y-1'>
                <p className='font-medium'>
                  {t('Final Bridged Response Summary')}
                </p>
                <pre className='bg-muted/40 max-h-56 overflow-auto rounded-lg border p-3 font-mono text-[11px]'>
                  {prettyJson(recordDetailQuery.data.bridged_response)}
                </pre>
              </div>

              <div className='space-y-1'>
                <p className='font-medium'>{t('Sanitized Request Headers')}</p>
                <pre className='bg-muted/40 max-h-40 overflow-auto rounded-lg border p-3 font-mono text-[11px]'>
                  {prettyJson(recordDetailQuery.data.request_headers)}
                </pre>
              </div>
            </div>
          )}
          {!recordDetailQuery.isPending && !recordDetailQuery.data && (
            <p className='text-muted-foreground text-xs'>
              {t('This trace record has rotated out of the buffer.')}
            </p>
          )}

          <DialogFooter showCloseButton />
        </DialogContent>
      </Dialog>
    </div>
  )
}
