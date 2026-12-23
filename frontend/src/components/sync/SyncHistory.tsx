import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { ArrowLeft, ArrowClockwise } from '@phosphor-icons/react'
import { Badge } from '@astryxdesign/core/Badge'
import { Button } from '@astryxdesign/core/Button'
import { Icon } from '@astryxdesign/core/Icon'
import { Text } from '@astryxdesign/core/Text'
import { DialogActions, DialogLayout } from '@/components/shared/DialogForm'
import { FactRow, FactTable } from '@/components/shared/FactTable'
import { useSyncHistory } from '@/features/sync/hooks'
import type { SyncHistoryEntry } from '@/features/sync/api'
import { formatDateTime, formatSpan } from '@/lib/utils'
import { SyncContinuity } from './SyncContinuity'

const otherNames: Record<string, string> = {
  bricks: 'Bricks',
  'enable-banking': 'Enable Banking',
  finary: 'Finary',
  revolut: 'Revolut',
  'trade-republic': 'Trade Republic',
}

function Observation({ row, provider }: { row: SyncHistoryEntry; provider?: string }) {
  const { t } = useTranslation()
  // A rejected request tells us when we noticed the expiry. The actual
  // deadline can be anywhere after the last good read.
  const age = row.startedAt && formatSpan(row.startedAt, row.at)
  const failed = row.kind === 'failed'
  return (
    <li className="flex min-w-0 flex-col gap-1 border-b border-[var(--color-border)] py-3 last:border-b-0">
      {provider && <Text type="supporting" color="secondary">{provider}</Text>}
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <Text weight="semibold">{t(`sync.history.${row.kind}`)}</Text>
        <Text type="supporting" color="secondary">{formatDateTime(row.at)}</Text>
      </div>
      {failed && (
        <div className="flex flex-wrap items-center gap-2">
          {row.stage && <Text type="supporting">{t(`sync.history.${row.stage}`)}</Text>}
          {row.needsReauth && <Badge variant="warning" label={t('sync.history.reauth')} />}
          {row.code !== 'UNKNOWN' && <Text type="supporting" color="secondary" wordBreak="break-all"><code>{row.code}</code></Text>}
        </div>
      )}
      {age && <Text type="supporting" color="secondary">{t('sync.history.elapsed', { duration: age })}</Text>}
    </li>
  )
}

interface Props {
  providers: { type: string; name: string }[]
  onBack: () => void
  onClose: () => void
}

export function SyncHistory({ providers, onBack, onClose }: Props) {
  const { t } = useTranslation()
  const { history, continuity, clear } = useSyncHistory()
  const [selected, setSelected] = useState<string>()
  const [confirm, setConfirm] = useState(false)
  const entries = history.data ?? []
  const sources = [...new Set(entries.map(row => row.source))]
  const source = sources.length === 1 ? sources[0] : sources.find(id => id === selected)
  // The API already orders events across sources, including simultaneous
  // completions. A member can filter down to all 30 events for one connector.
  const rows = source ? entries.filter(row => row.source === source) : entries.slice(0, 30)
  const banks = source ? (continuity.data ?? []).filter(bank => bank.source === source) : []
  // An older server, or a failed read of the summary, still leaves this date in the events.
  const success = source && banks.length === 0 && rows.find(row => row.kind === 'synced')
  const name = (id: string) => providers.find(p => p.type === id)?.name
    ?? otherNames[id] ?? (id === 'wallets' ? t('sync.wallets.title')
      : id === 'crypto-exchanges' ? t('sync.exchanges.title') : id)

  return (
    <DialogLayout
      title={t('sync.history.title')}
      step={confirm ? 'clear' : 'history'}
      onClose={onClose}
      error={clear.isError ? t('sync.history.clearError') : undefined}
      footer={confirm ? (
        <DialogActions>
          <Button variant="secondary" label={t('common.cancel')} isDisabled={clear.isPending}
            onClick={() => { clear.reset(); setConfirm(false) }} />
          <Button variant="primary" label={t('sync.history.confirm')} isLoading={clear.isPending}
            onClick={() => clear.mutate(undefined, { onSuccess: () => setConfirm(false) })} />
        </DialogActions>
      ) : (
        <DialogActions>
          {entries.length > 0 && <Button variant="ghost" label={t('sync.history.clear')} onClick={() => setConfirm(true)} />}
          <Button variant="secondary" icon={<Icon icon={ArrowLeft} />} label={t('common.back')} onClick={onBack} />
        </DialogActions>
      )}
    >
      {confirm ? (
        <Text>{t('sync.history.question')}</Text>
      ) : history.isLoading ? (
        <Text role="status">{t('common.loading')}</Text>
      ) : history.isError ? (
        <>
          <Text role="alert">{t('sync.history.unavailable')}</Text>
          <Button label={t('common.retry')} variant="secondary" onClick={() => void history.refetch()} />
        </>
      ) : entries.length === 0 ? (
        <Text color="secondary">{t('sync.history.empty')}</Text>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-2">
            {sources.length > 1 && (
              <Button label={t('sync.history.all')} aria-pressed={!source}
                variant={!source ? 'primary' : 'secondary'} size="sm" onClick={() => setSelected(undefined)} />
            )}
            {sources.map(id => (
              <Button key={id} label={name(id)} aria-pressed={id === source}
                variant={id === source ? 'primary' : 'secondary'} size="sm" onClick={() => setSelected(id)} />
            ))}
          </div>
          {banks.map((bank, i) => (
            <SyncContinuity key={i} bank={bank} title={banks.length > 1 ? bank.name ?? name(bank.source) : undefined} />
          ))}
          {success && (
            <FactTable label={t('sync.continuity.title')}>
              <FactRow label={t('sync.history.lastSuccess')} value={formatDateTime(success.at)} />
            </FactTable>
          )}
          {!source && <Text type="supporting" color="secondary">{t('sync.history.limit')}</Text>}
          <Button icon={<Icon icon={ArrowClockwise} />} variant="ghost" label={t('sync.history.refresh')}
            isLoading={history.isFetching} onClick={() => { void history.refetch(); void continuity.refetch() }} />
          <ol className="flex flex-col" aria-label={source ? name(source) : t('sync.history.all')}>
            {rows.map((row, i) => <Observation key={`${row.source}-${i}`} row={row} provider={source ? undefined : name(row.source)} />)}
          </ol>
        </>
      )}
    </DialogLayout>
  )
}
