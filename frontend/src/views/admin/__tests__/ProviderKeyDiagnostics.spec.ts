// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createApp, h, nextTick, type App } from 'vue'
import { createMemoryHistory, createRouter, RouterView, type Router } from 'vue-router'
import { createI18n } from '@/i18n'
import ProviderKeyDiagnostics from '../ProviderKeyDiagnostics.vue'

const {
  getProviderKeyDiagnosticsMock,
  clearProviderKeyDiagnosticsMock,
  getProvidersSummaryMock,
  testModelMock,
  queryProviderModelsMock,
  toastSuccessMock,
  toastErrorMock,
} = vi.hoisted(() => ({
  getProviderKeyDiagnosticsMock: vi.fn(),
  clearProviderKeyDiagnosticsMock: vi.fn(),
  getProvidersSummaryMock: vi.fn(),
  testModelMock: vi.fn(),
  queryProviderModelsMock: vi.fn(),
  toastSuccessMock: vi.fn(),
  toastErrorMock: vi.fn(),
}))

vi.mock('@/api/endpoints/providers', async (importOriginal) => ({
  ...await importOriginal<typeof import('@/api/endpoints/providers')>(),
  getProviderKeyDiagnostics: getProviderKeyDiagnosticsMock,
  clearProviderKeyDiagnostics: clearProviderKeyDiagnosticsMock,
  getProvidersSummary: getProvidersSummaryMock,
  testModel: testModelMock,
}))

vi.mock('@/api/admin', () => ({
  adminApi: {
    queryProviderModels: queryProviderModelsMock,
  },
}))

vi.mock('@/composables/useToast', () => ({
  useToast: () => ({
    success: toastSuccessMock,
    error: toastErrorMock,
  }),
}))

let mountedApp: App | null = null
let mountedRoot: HTMLElement | null = null
let mountedRouter: Router | null = null

async function settle() {
  for (let index = 0; index < 8; index += 1) {
    await Promise.resolve()
    await nextTick()
  }
}

async function mountView() {
  const root = document.createElement('div')
  document.body.appendChild(root)
  mountedRoot = root
  mountedRouter = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/admin/providers', name: 'ProviderManagement', component: { render: () => h('div') } },
      {
        path: '/admin/providers/key-diagnostics',
        name: 'ProviderKeyDiagnostics',
        component: ProviderKeyDiagnostics,
      },
    ],
  })
  await mountedRouter.push('/admin/providers/key-diagnostics')
  await mountedRouter.isReady()
  mountedApp = createApp({ render: () => h(RouterView) })
  mountedApp.use(mountedRouter)
  mountedApp.use(createI18n())
  mountedApp.mount(root)
  await settle()
  return { root, router: mountedRouter }
}

function unmountView() {
  mountedApp?.unmount()
  mountedRoot?.remove()
  mountedApp = null
  mountedRoot = null
  mountedRouter = null
}

describe('ProviderKeyDiagnostics view', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    getProvidersSummaryMock.mockResolvedValue({
      total: 1,
      page: 1,
      page_size: 200,
      items: [{ id: 'prov-1', name: 'OpenAI Primary' }],
    })
    getProviderKeyDiagnosticsMock.mockResolvedValue({
      total: 2,
      page: 1,
      page_size: 50,
      items: [
        {
          provider_id: 'prov-1',
          provider_name: 'OpenAI Primary',
          key_id: 'key-1',
          key_name: 'Account One',
          last_diagnostic: {
            observed_at_ms: 1700000000000,
            kind: 'upstream_error',
            reason_code: 'rate_limit',
            http_status: 429,
            upstream_code: 'INSUFFICIENT_G1_CREDITS_BALANCE',
            request_id: 'req-429',
            model: 'gpt-5',
            endpoint_id: 'ep-1',
            api_format: 'openai',
          },
        },
        {
          provider_id: 'prov-1',
          provider_name: 'OpenAI Primary',
          key_id: 'key-2',
          key_name: 'Account Two',
          last_diagnostic: {
            observed_at_ms: 1699999000000,
            kind: 'scheduling_skip',
            reason_code: 'pool_score_member_missing',
            http_status: null,
            upstream_code: null,
            request_id: 'req-skip',
            model: 'gpt-5',
            endpoint_id: 'ep-1',
            api_format: 'openai',
          },
        },
      ],
    })
    clearProviderKeyDiagnosticsMock.mockResolvedValue({
      cleared: 1,
      message: '已清除 1 条 Key 诊断记录',
    })
    testModelMock.mockResolvedValue({
      success: true,
      attempts: [
        {
          status: 'success',
          status_code: 200,
          latency_ms: 145,
        },
      ],
    })
  })

  afterEach(() => {
    unmountView()
  })

  it('loads issues view by default, switches to all view, and runs direct test + clear', async () => {
    const { root } = await mountView()

    expect(getProviderKeyDiagnosticsMock).toHaveBeenCalledWith({
      view: 'issues',
      provider_id: undefined,
      search: undefined,
      model: undefined,
      page: 1,
      page_size: 50,
    })
    expect(root.textContent).toContain('Account One')
    expect(root.textContent).toContain('INSUFFICIENT_G1_CREDITS_BALANCE')
    expect(root.textContent).toContain('评分成员缺失（账号停用或已删）')

    root.querySelector<HTMLButtonElement>('[data-testid="key-diagnostics-view-all"]')!.click()
    await settle()
    expect(getProviderKeyDiagnosticsMock).toHaveBeenLastCalledWith({
      view: 'all',
      provider_id: undefined,
      search: undefined,
      model: undefined,
      page: 1,
      page_size: 50,
    })

    root.querySelector<HTMLButtonElement>('[data-testid="key-diagnostic-test-key-1"]')!.click()
    await settle()
    expect(testModelMock).toHaveBeenCalledWith(
      {
        provider_id: 'prov-1',
        api_key_id: 'key-1',
        model_name: 'gpt-5',
        endpoint_id: 'ep-1',
        api_format: 'openai',
        mode: 'direct',
        apply_model_mapping: false,
      },
      expect.objectContaining({ signal: expect.any(AbortSignal) }),
    )
    expect(
      root.querySelector('[data-testid="key-diagnostic-test-result-key-1"]')?.textContent,
    ).toContain('直测通过')

    root.querySelector<HTMLButtonElement>('[data-testid="key-diagnostic-clear-key-1"]')!.click()
    await settle()
    expect(clearProviderKeyDiagnosticsMock).toHaveBeenCalledWith(['key-1'])
    expect(toastSuccessMock).toHaveBeenCalledWith('已清除 1 条 Key 诊断记录')
  })

  it('supports batch selection and batch clear', async () => {
    const { root } = await mountView()

    const selectAll = root.querySelector<HTMLInputElement>(
      '[data-testid="key-diagnostics-select-all"]',
    )!
    selectAll.checked = true
    selectAll.dispatchEvent(new Event('change'))
    await settle()

    const batchBtn = root.querySelector<HTMLButtonElement>(
      '[data-testid="key-diagnostics-batch-clear"]',
    )!
    expect(batchBtn.disabled).toBe(false)
    batchBtn.click()
    await settle()

    expect(clearProviderKeyDiagnosticsMock).toHaveBeenCalledWith(['key-1', 'key-2'])
  })

  it('renders error state when list API fails', async () => {
    getProviderKeyDiagnosticsMock.mockRejectedValueOnce(new Error('network error'))
    const { root } = await mountView()

    expect(root.querySelector('[data-testid="key-diagnostics-error"]')).not.toBeNull()
  })
})
