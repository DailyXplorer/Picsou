import { useTranslation } from 'react-i18next'
import { Heading } from '@astryxdesign/core/Heading'
import { FactRow, FactTable } from '@/components/shared/FactTable'
import type { ObservedBank, ObservedConnection } from '@/features/sync/api'
import { formatDate, formatDateTime, formatNumber, formatSpan } from '@/lib/utils'

/**
 * What the connection is proven to have lasted: up to its last good read. The bank may have ended
 * it any time between that read and the refusal, so the refusal's own date would overstate it.
 */
const proven = (life: ObservedConnection): [string, string] | null =>
  life.syncedAt ? [life.signedInAt ?? life.firstSeenAt, life.syncedAt] : null

const length = (life: ObservedConnection) => {
  const span = proven(life)
  return span ? Date.parse(span[1]) - Date.parse(span[0]) : 0
}

interface Props {
  bank: ObservedBank
  /** Names the bank when its provider serves several. */
  title?: string
}

export function SyncContinuity({ bank, title }: Props) {
  const { t } = useTranslation()
  const [latest] = bank.connections
  if (!latest) return null
  const longest = bank.connections.reduce((best, life) => (length(life) > length(best) ? life : best))
  const span = (life: ObservedConnection) => {
    const dates = proven(life)
    return dates && formatSpan(...dates)
  }
  const open = !latest.endedAt && !latest.interruptedAt
  const lastSuccess = bank.connections.flatMap(life => life.syncedAt ?? []).sort((a, b) => Date.parse(b) - Date.parse(a))[0]
  // The day of a new sign-in belongs to both connections.
  const synced = Math.min(bank.observedDays, bank.connections.reduce((sum, life) => sum + life.days.synced, 0))
  const stopped = bank.connections.reduce((sum, life) => sum + life.days.stopped, 0)

  return (
    <section className="flex flex-col gap-2">
      {title && <Heading level={3}>{title}</Heading>}
      <FactTable label={title ?? t('sync.continuity.title')}>
        {lastSuccess && <FactRow id="last-success" label={t('sync.history.lastSuccess')} value={formatDateTime(lastSuccess)} />}
        {!latest.endedAt && latest.interruptedAt && (
          <FactRow id="interrupted" label={t('sync.continuity.interrupted')} value={formatDateTime(latest.interruptedAt)}
            detail={latest.cause && latest.cause !== 'unknown' ? t(`sync.continuity.${latest.cause}`) : undefined} />
        )}
        {span(latest) && (
          <FactRow id="latest" label={t(open ? 'sync.continuity.current' : 'sync.continuity.last')} value={span(latest)}
            help={{ label: t('sync.continuity.spanHelpLabel'), content: t('sync.continuity.spanHelp') }} />
        )}
        {longest !== latest && span(longest) && (
          <FactRow id="longest" label={t('sync.continuity.longest')} value={span(longest)} />
        )}
        {bank.validUntil && <FactRow id="valid-until" label={t('sync.continuity.validUntil')} value={formatDate(bank.validUntil)} />}
        <FactRow id="interruptions" label={t('sync.continuity.interruptions')} value={formatNumber(bank.interruptions)}
          help={{ label: t('sync.continuity.interruptionsHelpLabel'), content: t('sync.continuity.interruptionsHelp') }} />
        <FactRow id="synced-days" label={t('sync.continuity.syncedDays')}
          value={t('sync.continuity.ratio', { synced: formatNumber(synced), observed: formatNumber(bank.observedDays) })}
          detail={stopped > 0 ? t('sync.continuity.stopped', { count: stopped }) : undefined} />
      </FactTable>
    </section>
  )
}
