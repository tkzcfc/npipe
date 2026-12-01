/**
 * 带宽限速在接口里以 KiB/s 传输，0 表示不限速。界面按 1024 进制显示为 KB/s、MB/s，
 * 与 formatBytes 的单位保持一致。
 */

export type BandwidthUnit = 'KB' | 'MB'

export const MAX_BANDWIDTH_LIMIT = 4294967295

const FACTOR: Record<BandwidthUnit, number> = { KB: 1, MB: 1024 }

/** 格式化非零限速值，如 512 KB/s、1.5 MB/s。0 由调用方显示为“不限速”。 */
export function formatBandwidthLimit(kib: number): string {
  const units = ['KB/s', 'MB/s', 'GB/s']
  let value = Math.max(0, Number(kib) || 0)
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit += 1
  }
  const text = Number.isInteger(value) ? String(value) : value.toFixed(2).replace(/\.?0+$/, '')
  return `${text} ${units[unit]}`
}

/** 拆成编辑框里的数值和单位；只有能用两位小数精确表示时才换算成 MB。 */
export function splitBandwidthLimit(kib: number): { amount: string; unit: BandwidthUnit } {
  if (kib >= 1024 && Number.isInteger((kib * 100) / 1024)) {
    return { amount: String(kib / 1024), unit: 'MB' }
  }
  return { amount: kib > 0 ? String(kib) : '', unit: 'KB' }
}

/** 把编辑框内容换算成 KiB/s；不是正数或超出范围时返回 undefined。 */
export function joinBandwidthLimit(amount: string, unit: BandwidthUnit): number | undefined {
  const text = amount.trim()
  if (!/^\d+(\.\d+)?$/.test(text)) return undefined
  const kib = Math.round(Number(text) * FACTOR[unit])
  if (!Number.isFinite(kib) || kib < 1 || kib > MAX_BANDWIDTH_LIMIT) return undefined
  return kib
}
