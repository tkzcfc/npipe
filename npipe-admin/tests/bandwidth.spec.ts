import { describe, expect, it } from 'vitest'
import { formatBandwidthLimit, joinBandwidthLimit, splitBandwidthLimit } from '../src/utils/bandwidth'

describe('bandwidth helpers', () => {
  it('formats KiB/s values with 1024-based units', () => {
    expect(formatBandwidthLimit(512)).toBe('512 KB/s')
    expect(formatBandwidthLimit(1536)).toBe('1.5 MB/s')
    expect(formatBandwidthLimit(1024 * 1024 * 3)).toBe('3 GB/s')
  })

  it('splits into MB only when the value round-trips exactly', () => {
    expect(splitBandwidthLimit(1536)).toEqual({ amount: '1.5', unit: 'MB' })
    expect(splitBandwidthLimit(1500)).toEqual({ amount: '1500', unit: 'KB' })
    expect(splitBandwidthLimit(100)).toEqual({ amount: '100', unit: 'KB' })
    const { amount, unit } = splitBandwidthLimit(1536)
    expect(joinBandwidthLimit(amount, unit)).toBe(1536)
  })

  it('rejects empty, zero, negative and oversized input', () => {
    expect(joinBandwidthLimit('', 'KB')).toBeUndefined()
    expect(joinBandwidthLimit('0', 'MB')).toBeUndefined()
    expect(joinBandwidthLimit('-1', 'KB')).toBeUndefined()
    expect(joinBandwidthLimit('abc', 'KB')).toBeUndefined()
    expect(joinBandwidthLimit('99999999', 'MB')).toBeUndefined()
    expect(joinBandwidthLimit('2', 'MB')).toBe(2048)
    expect(joinBandwidthLimit(' 0.5 ', 'MB')).toBe(512)
  })
})
