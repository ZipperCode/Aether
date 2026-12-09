import { computed, onBeforeUnmount, reactive, ref } from 'vue'
import { isAxiosError } from 'axios'
import { adminApi } from '@/api/admin'
import {
  clearProviderKeyDiagnostics,
  getProviderKeyDiagnostics,
  getProvidersSummary,
  testModel,
  type ProviderKeyDiagnosticItem,
  type ProviderKeyDiagnosticsView,
  type TestModelResponse,
} from '@/api/endpoints/providers'
import { parseApiError } from '@/utils/errorParser'

export interface KeyDiagnosticProviderOption {
  id: string
  name: string
}

export interface KeyDiagnosticInlineTestResult {
  testing: boolean
  status: 'idle' | 'success' | 'failed'
  modelName: string
  statusCode: number | null
  latencyMs: number | null
  errorMessage: string | null
  responsePreview: string | null
}

function isAbortError(err: unknown): boolean {
  if (isAxiosError(err) && err.code === 'ERR_CANCELED') {
    return true
  }
  return err instanceof Error && err.name === 'AbortError'
}
function extractInlineFailureMessage(response: TestModelResponse): string {
  const failedAttempt = response.attempts?.find(attempt => attempt.status === 'failed')
    ?? response.attempts?.[0]
  if (failedAttempt?.error_message?.trim()) {
    return failedAttempt.error_message.trim()
  }
  if (response.error?.trim()) {
    return response.error.trim()
  }
  const upstreamError = response.data?.response?.error
  if (typeof upstreamError === 'string' && upstreamError.trim()) {
    return upstreamError.trim()
  }
  if (upstreamError && typeof upstreamError === 'object' && upstreamError.message?.trim()) {
    return upstreamError.message.trim()
  }
  return '测试失败'
}

function extractInlineSuccessPreview(response: TestModelResponse): string | null {
  const content = response.data?.response?.choices?.[0]?.message?.content
  if (typeof content === 'string' && content.trim()) {
    return content.trim().slice(0, 120)
  }
  return null
}

export function useProviderKeyDiagnostics() {
  const items = ref<ProviderKeyDiagnosticItem[]>([])
  const total = ref(0)
  const page = ref(1)
  const pageSize = ref(50)
  const loading = ref(false)
  const error = ref<string | null>(null)

  const view = ref<ProviderKeyDiagnosticsView>('issues')
  const providerId = ref('all')
  const search = ref('')
  const model = ref('')

  const providerOptions = ref<KeyDiagnosticProviderOption[]>([])
  const selectedKeyIds = ref<string[]>([])
  const clearingKeyIds = reactive<Record<string, boolean>>({})
  const batchClearing = ref(false)
  const testResultsByKeyId = reactive<Record<string, KeyDiagnosticInlineTestResult>>({})

  let loadSeq = 0
  const testSeqByKeyId = new Map<string, number>()
  const testAbortByKeyId = new Map<string, AbortController>()

  const hasActiveFilters = computed(() =>
    providerId.value !== 'all'
    || search.value.trim().length > 0
    || model.value.trim().length > 0,
  )

  const clearableItems = computed(() =>
    items.value.filter(item => item.last_diagnostic !== null),
  )

  const selectedClearableKeyIds = computed(() => {
    const clearableSet = new Set(clearableItems.value.map(item => item.key_id))
    return selectedKeyIds.value.filter(keyId => clearableSet.has(keyId))
  })

  const allClearableSelected = computed(() =>
    clearableItems.value.length > 0
    && selectedClearableKeyIds.value.length === clearableItems.value.length,
  )

  async function loadProviderOptions(): Promise<void> {
    try {
      const response = await getProvidersSummary({ page: 1, page_size: 200 })
      providerOptions.value = response.items.map(provider => ({
        id: provider.id,
        name: provider.name,
      }))
    } catch {
      // 提供商筛选项加载失败不阻断诊断列表主链路。
    }
  }

  async function loadDiagnostics(): Promise<void> {
    const seq = ++loadSeq
    loading.value = true
    error.value = null
    try {
      const response = await getProviderKeyDiagnostics({
        view: view.value,
        provider_id: providerId.value !== 'all' ? providerId.value : undefined,
        search: search.value.trim() || undefined,
        model: model.value.trim() || undefined,
        page: page.value,
        page_size: pageSize.value,
      })
      if (seq !== loadSeq) return
      items.value = response.items
      total.value = response.total
      page.value = response.page
      pageSize.value = response.page_size
      const visibleClearable = new Set(
        response.items
          .filter(item => item.last_diagnostic !== null)
          .map(item => item.key_id),
      )
      selectedKeyIds.value = selectedKeyIds.value.filter(keyId => visibleClearable.has(keyId))
    } catch (err: unknown) {
      if (seq !== loadSeq) return
      error.value = parseApiError(err, '加载 Key 诊断记录失败')
    } finally {
      if (seq === loadSeq) {
        loading.value = false
      }
    }
  }

  function setView(nextView: ProviderKeyDiagnosticsView): void {
    if (view.value === nextView) return
    view.value = nextView
    page.value = 1
    selectedKeyIds.value = []
    void loadDiagnostics()
  }

  function resetFilters(): void {
    providerId.value = 'all'
    search.value = ''
    model.value = ''
    page.value = 1
    selectedKeyIds.value = []
    void loadDiagnostics()
  }

  function toggleSelectKey(keyId: string, checked: boolean): void {
    if (checked) {
      if (!selectedKeyIds.value.includes(keyId)) {
        selectedKeyIds.value = [...selectedKeyIds.value, keyId]
      }
    } else {
      selectedKeyIds.value = selectedKeyIds.value.filter(id => id !== keyId)
    }
  }

  function toggleSelectAllClearable(checked: boolean): void {
    selectedKeyIds.value = checked
      ? clearableItems.value.map(item => item.key_id)
      : []
  }

  async function clearKeys(keyIds: string[]): Promise<{ cleared: number; message: string }> {
    const normalized = Array.from(new Set(keyIds.map(id => id.trim()).filter(Boolean)))
    if (normalized.length === 0) {
      return { cleared: 0, message: '' }
    }
    const isBatch = normalized.length > 1
    if (isBatch) {
      batchClearing.value = true
    }
    for (const id of normalized) {
      clearingKeyIds[id] = true
    }
    try {
      const result = await clearProviderKeyDiagnostics(normalized)
      selectedKeyIds.value = selectedKeyIds.value.filter(id => !normalized.includes(id))
      if (
        view.value === 'issues'
        && page.value > 1
        && items.value.length <= normalized.length
      ) {
        page.value = Math.max(1, page.value - 1)
      }
      await loadDiagnostics()
      return result
    } finally {
      if (isBatch) {
        batchClearing.value = false
      }
      for (const id of normalized) {
        delete clearingKeyIds[id]
      }
    }
  }

  async function resolveTestModelName(item: ProviderKeyDiagnosticItem): Promise<string | null> {
    const diagnosticModel = item.last_diagnostic?.model?.trim()
    if (diagnosticModel) {
      return diagnosticModel
    }
    const filterModel = model.value.trim()
    if (filterModel) {
      return filterModel
    }
    try {
      const queryResponse = await adminApi.queryProviderModels(item.provider_id, item.key_id, false)
      const firstModel = queryResponse.data?.models?.find(entry => entry?.id?.trim())?.id?.trim()
      return firstModel || null
    } catch {
      return null
    }
  }

  async function testKeyConnectivity(
    item: ProviderKeyDiagnosticItem,
    explicitModel?: string,
  ): Promise<KeyDiagnosticInlineTestResult | null> {
    const keyId = item.key_id
    const prevController = testAbortByKeyId.get(keyId)
    if (prevController) {
      prevController.abort()
      testAbortByKeyId.delete(keyId)
    }

    const seq = (testSeqByKeyId.get(keyId) ?? 0) + 1
    testSeqByKeyId.set(keyId, seq)

    const controller = new AbortController()
    testAbortByKeyId.set(keyId, controller)

    testResultsByKeyId[keyId] = {
      testing: true,
      status: testResultsByKeyId[keyId]?.status ?? 'idle',
      modelName: explicitModel?.trim() || item.last_diagnostic?.model?.trim() || '',
      statusCode: null,
      latencyMs: null,
      errorMessage: null,
      responsePreview: null,
    }

    try {
      const targetModel = explicitModel?.trim() || await resolveTestModelName(item)
      if (testSeqByKeyId.get(keyId) !== seq) {
        return null
      }
      if (!targetModel) {
        const failedResult: KeyDiagnosticInlineTestResult = {
          testing: false,
          status: 'failed',
          modelName: '',
          statusCode: null,
          latencyMs: null,
          errorMessage: '未找到可测试的模型，请先在上方模型框输入模型名后重试',
          responsePreview: null,
        }
        testResultsByKeyId[keyId] = failedResult
        return failedResult
      }

      testResultsByKeyId[keyId].modelName = targetModel
      const response = await testModel(
        {
          provider_id: item.provider_id,
          api_key_id: item.key_id,
          model_name: targetModel,
          endpoint_id: item.last_diagnostic?.endpoint_id ?? undefined,
          api_format: item.last_diagnostic?.api_format ?? undefined,
          mode: 'direct',
          apply_model_mapping: false,
        },
        { signal: controller.signal },
      )
      if (testSeqByKeyId.get(keyId) !== seq) {
        return null
      }

      const primaryAttempt = response.attempts?.find(attempt => attempt.status === 'success')
        ?? response.attempts?.find(attempt => attempt.status === 'failed')
        ?? response.attempts?.[0]
        ?? null

      const result: KeyDiagnosticInlineTestResult = {
        testing: false,
        status: response.success ? 'success' : 'failed',
        modelName: targetModel,
        statusCode: primaryAttempt?.status_code
          ?? response.candidate_summary?.winning_status_code
          ?? response.data?.response?.status_code
          ?? null,
        latencyMs: primaryAttempt?.latency_ms
          ?? response.candidate_summary?.winning_latency_ms
          ?? null,
        errorMessage: response.success ? null : extractInlineFailureMessage(response),
        responsePreview: response.success ? extractInlineSuccessPreview(response) : null,
      }
      testResultsByKeyId[keyId] = result
      return result
    } catch (err: unknown) {
      if (testSeqByKeyId.get(keyId) !== seq) {
        return null
      }
      if (isAbortError(err)) {
        testResultsByKeyId[keyId].testing = false
        return testResultsByKeyId[keyId]
      }
      const failedResult: KeyDiagnosticInlineTestResult = {
        testing: false,
        status: 'failed',
        modelName: testResultsByKeyId[keyId]?.modelName ?? '',
        statusCode: isAxiosError(err) ? (err.response?.status ?? null) : null,
        latencyMs: null,
        errorMessage: parseApiError(err, '连通性测试失败'),
        responsePreview: null,
      }
      testResultsByKeyId[keyId] = failedResult
      return failedResult
    } finally {
      if (testAbortByKeyId.get(keyId) === controller) {
        testAbortByKeyId.delete(keyId)
      }
    }
  }

  onBeforeUnmount(() => {
    for (const controller of testAbortByKeyId.values()) {
      controller.abort()
    }
    testAbortByKeyId.clear()
  })

  return {
    items,
    total,
    page,
    pageSize,
    loading,
    error,
    view,
    providerId,
    search,
    model,
    providerOptions,
    selectedKeyIds,
    clearingKeyIds,
    batchClearing,
    testResultsByKeyId,
    hasActiveFilters,
    clearableItems,
    selectedClearableKeyIds,
    allClearableSelected,
    loadProviderOptions,
    loadDiagnostics,
    setView,
    resetFilters,
    toggleSelectKey,
    toggleSelectAllClearable,
    clearKeys,
    testKeyConnectivity,
  }
}
