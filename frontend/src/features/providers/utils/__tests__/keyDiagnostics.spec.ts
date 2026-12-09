import { describe, expect, it } from 'vitest'
import { formatCandidateSkipReason } from '@/features/usage/utils/skipReason'
import {
  formatDiagnosticKindLabel,
  formatDiagnosticReasonLabel,
  formatDiagnosticTimestamp,
} from '../keyDiagnostics'

describe('keyDiagnostics utils', () => {
  it('formats updated pool_score_member_missing skip reason label', () => {
    expect(formatCandidateSkipReason('pool_score_member_missing')).toBe(
      '评分成员缺失（账号停用或已删）',
    )
    expect(
      formatDiagnosticReasonLabel({
        observed_at_ms: 1700000000000,
        kind: 'scheduling_skip',
        reason_code: 'pool_score_member_missing',
        http_status: null,
        upstream_code: null,
        request_id: null,
        model: null,
        endpoint_id: null,
        api_format: null,
      }),
    ).toBe('评分成员缺失（账号停用或已删）')
  })

  it('formats diagnostic kinds and canonical error reasons', () => {
    expect(formatDiagnosticKindLabel('upstream_error')).toBe('上游错误')
    expect(formatDiagnosticKindLabel('execution_error')).toBe('执行异常')
    expect(formatDiagnosticKindLabel('scheduling_skip')).toBe('调度跳过')
    expect(
      formatDiagnosticReasonLabel({
        observed_at_ms: 1700000000000,
        kind: 'upstream_error',
        reason_code: 'rate_limit',
        http_status: 429,
        upstream_code: 'INSUFFICIENT_G1_CREDITS_BALANCE',
        request_id: 'req-1',
        model: 'gemini-4-neon',
        endpoint_id: 'ep-1',
        api_format: 'gemini',
      }),
    ).toBe('限流 / 额度不足')
    expect(formatDiagnosticTimestamp(0)).toBe('—')
  })
})
