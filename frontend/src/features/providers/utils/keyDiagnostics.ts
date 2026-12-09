import type {
  ProviderKeyDiagnostic,
  ProviderKeyDiagnosticKind,
} from '@/api/endpoints/providers'
import { formatCandidateSkipReason } from '@/features/usage/utils/skipReason'

export const DIAGNOSTIC_KIND_LABELS: Record<ProviderKeyDiagnosticKind, string> = {
  upstream_error: '上游错误',
  execution_error: '执行异常',
  scheduling_skip: '调度跳过',
}

export const DIAGNOSTIC_REASON_LABELS: Record<string, string> = {
  rate_limit: '限流 / 额度不足',
  quota_exhausted: '额度耗尽',
  auth_error: '鉴权失败',
  permission_denied: '权限不足',
  not_found: '资源不存在',
  bad_request: '请求参数无效',
  invalid_request: '请求无效',
  context_length_exceeded: '上下文长度超限',
  content_filter: '内容安全拦截',
  service_unavailable: '上游服务不可用',
  server_error: '上游服务端错误',
  overloaded: '上游过载',
  bad_gateway: '网关错误',
  gateway_timeout: '上游网关超时',
  timeout: '请求超时',
  request_timeout: '请求超时',
  stream_terminal_error: '流式响应异常中断',
  stream_http_error: '流式传输中断',
  stream_error: '流式处理异常',
  transport_error: '网络传输异常',
  connection_error: '上游连接失败',
  upstream_error: '上游返回错误',
  execution_error: '执行异常',
  proxy_error: '代理通道异常',
  response_parse_error: '响应解析失败',
  unclassified_error: '未归类错误',
}

export function formatDiagnosticKindLabel(kind: ProviderKeyDiagnosticKind): string {
  return DIAGNOSTIC_KIND_LABELS[kind] ?? kind
}

export function formatDiagnosticReasonLabel(diagnostic: ProviderKeyDiagnostic): string {
  if (diagnostic.kind === 'scheduling_skip') {
    return formatCandidateSkipReason(diagnostic.reason_code) || diagnostic.reason_code
  }
  const normalized = diagnostic.reason_code.trim()
  if (!normalized) return '未知原因'
  return DIAGNOSTIC_REASON_LABELS[normalized]
    ?? formatCandidateSkipReason(normalized)
    ?? normalized
}

export function getDiagnosticKindBadgeClass(kind: ProviderKeyDiagnosticKind): string {
  switch (kind) {
    case 'upstream_error':
      return 'border-destructive/30 bg-destructive/10 text-destructive'
    case 'execution_error':
      return 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300'
    case 'scheduling_skip':
      return 'border-border bg-muted/60 text-muted-foreground'
  }
}

export function formatDiagnosticTimestamp(observedAtMs: number): string {
  if (!Number.isFinite(observedAtMs) || observedAtMs <= 0) {
    return '—'
  }
  const date = new Date(observedAtMs)
  if (Number.isNaN(date.getTime())) {
    return '—'
  }
  const pad = (value: number) => String(value).padStart(2, '0')
  const year = date.getFullYear()
  const month = pad(date.getMonth() + 1)
  const day = pad(date.getDate())
  const hours = pad(date.getHours())
  const minutes = pad(date.getMinutes())
  const seconds = pad(date.getSeconds())
  return `${year}-${month}-${day} ${hours}:${minutes}:${seconds}`
}
