const localTime = new Intl.DateTimeFormat(undefined, {
  month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit',
})

export default function LocalTime({ timestamp }: { timestamp: string }) {
  const date = new Date(timestamp)
  if (!Number.isFinite(date.getTime())) return null
  const full = date.toISOString()
  return <time dateTime={full} title={full}>{localTime.format(date)}</time>
}
