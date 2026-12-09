<template>
  <div class="flex min-w-0 flex-col gap-4">
    <!-- 顶部返回与页头 -->
    <div class="space-y-1">
      <div class="flex items-center gap-2.5 min-w-0">
        <Button
          variant="ghost"
          size="sm"
          class="-ml-2 h-8 gap-1.5 px-2.5 text-muted-foreground hover:text-foreground"
          data-testid="key-diagnostics-back-btn"
          @click="router.push({ name: 'ProviderManagement' })"
        >
          <ArrowLeft class="h-4 w-4" />
          <span>{{ t('ui.providerManagement') }}</span>
        </Button>
        <div class="h-4 w-px bg-border" />
        <h1 class="text-base sm:text-lg font-semibold text-foreground truncate">
          {{ t('providers.keyDiagnostics.title') }}
        </h1>
      </div>
      <p class="text-xs text-muted-foreground">
        {{ t('providers.keyDiagnostics.subtitle') }}
      </p>
    </div>

    <Card variant="default">
      <KeyDiagnosticsToolbar
        :view="view"
        :total="total"
        :provider-id="providerId"
        :provider-options="providerOptions"
        :model="model"
        :search="search"
        :has-active-filters="hasActiveFilters"
        :selected-count="selectedClearableKeyIds.length"
        :batch-clearing="batchClearing"
        :loading="loading"
        @update:view="setView"
        @update:provider-id="handleProviderChange"
        @update:model="handleModelInput"
        @update:search="handleSearchInput"
        @search="triggerImmediateSearch"
        @reset-filters="resetFilters"
        @batch-clear="handleBatchClear"
        @refresh="loadDiagnostics"
      />

      <!-- 错误态 -->
      <div
        v-if="error && !loading"
        class="flex flex-col items-center justify-center gap-3 px-6 py-12 text-center"
        data-testid="key-diagnostics-error"
      >
        <AlertCircle class="h-8 w-8 text-destructive/80" />
        <div class="space-y-1">
          <p class="text-sm font-medium text-foreground">
            {{ error }}
          </p>
          <p class="text-xs text-muted-foreground">
            {{ t('providers.keyDiagnostics.errorHint') }}
          </p>
        </div>
        <Button
          variant="outline"
          size="sm"
          @click="loadDiagnostics"
        >
          {{ t('providers.keyDiagnostics.retry') }}
        </Button>
      </div>

      <!-- 加载态 -->
      <div
        v-else-if="loading && items.length === 0"
        class="flex items-center justify-center py-12"
        data-testid="key-diagnostics-loading"
      >
        <div class="h-8 w-8 animate-spin rounded-full border-b-2 border-primary" />
      </div>

      <!-- 空态 -->
      <div
        v-else-if="items.length === 0"
        class="flex flex-col items-center justify-center gap-2 px-6 py-14 text-center"
        data-testid="key-diagnostics-empty"
      >
        <CheckCircle2
          v-if="view === 'issues' && !hasActiveFilters"
          class="h-8 w-8 text-emerald-500/80"
        />
        <p class="text-sm font-medium text-foreground">
          {{ emptyTitle }}
        </p>
        <p class="text-xs text-muted-foreground">
          {{ emptyDescription }}
        </p>
        <div class="mt-2 flex items-center gap-2">
          <Button
            v-if="hasActiveFilters"
            variant="outline"
            size="sm"
            @click="resetFilters"
          >
            {{ t('ui.resetFilters') }}
          </Button>
          <Button
            v-if="view === 'issues' && !hasActiveFilters"
            variant="ghost"
            size="sm"
            @click="setView('all')"
          >
            {{ t('providers.keyDiagnostics.viewAllKeys') }}
          </Button>
        </div>
      </div>

      <!-- 桌面端表格 -->
      <div
        v-else
        class="hidden lg:block overflow-x-auto"
      >
        <Table class="table-fixed w-full">
          <TableHeader>
            <TableRow>
              <TableHead class="w-10 px-2.5 text-center">
                <Checkbox
                  :checked="allClearableSelected"
                  :indeterminate="selectedClearableKeyIds.length > 0 && !allClearableSelected"
                  :disabled="clearableItems.length === 0"
                  :aria-label="t('providers.keyDiagnostics.selectAllClearableAria')"
                  data-testid="key-diagnostics-select-all"
                  @update:checked="toggleSelectAllClearable"
                />
              </TableHead>
              <TableHead class="w-[21%] px-3">
                {{ t('providers.keyDiagnostics.colProviderKey') }}
              </TableHead>
              <TableHead class="w-[84px] px-2">
                {{ t('providers.keyDiagnostics.colType') }}
              </TableHead>
              <TableHead class="px-3">
                {{ t('providers.keyDiagnostics.colReason') }}
              </TableHead>
              <TableHead class="w-[18%] px-3">
                {{ t('providers.keyDiagnostics.colModelRequest') }}
              </TableHead>
              <TableHead class="w-[96px] px-2 text-right">
                {{ t('providers.keyDiagnostics.colObservedAt') }}
              </TableHead>
              <TableHead class="w-[116px] pl-2 pr-4 text-right">
                {{ t('providers.keyDiagnostics.colActions') }}
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            <TableRow
              v-for="item in items"
              :key="item.key_id"
              :data-testid="`key-diagnostic-row-${item.key_id}`"
            >
              <TableCell class="px-2.5 text-center align-top pt-3.5">
                <Checkbox
                  :checked="selectedKeyIds.includes(item.key_id)"
                  :disabled="item.last_diagnostic === null"
                  :aria-label="t('providers.keyDiagnostics.selectKeyAria', { name: item.key_name || item.key_id })"
                  :data-testid="`key-diagnostic-select-${item.key_id}`"
                  @update:checked="toggleSelectKey(item.key_id, $event)"
                />
              </TableCell>

              <TableCell class="px-3 align-top py-3">
                <div class="min-w-0 space-y-0.5">
                  <div
                    class="text-sm font-medium text-foreground truncate"
                    :title="item.key_name || item.key_id"
                  >
                    {{ item.key_name || item.key_id }}
                  </div>
                  <div class="flex items-center gap-1 text-xs text-muted-foreground min-w-0">
                    <span
                      class="truncate"
                      :title="item.provider_name"
                    >
                      {{ item.provider_name }}
                    </span>
                    <span class="text-border shrink-0">·</span>
                    <span
                      class="font-mono text-[11px] truncate"
                      :title="item.key_id"
                    >
                      {{ item.key_id }}
                    </span>
                  </div>
                </div>
              </TableCell>

              <TableCell class="px-2 align-top py-3">
                <Badge
                  v-if="item.last_diagnostic"
                  variant="outline"
                  class="font-normal text-xs whitespace-nowrap"
                  :class="getDiagnosticKindBadgeClass(item.last_diagnostic.kind)"
                >
                  {{ formatDiagnosticKindLabel(item.last_diagnostic.kind) }}
                </Badge>
                <span
                  v-else
                  class="text-xs text-muted-foreground"
                >
                  {{ t('providers.keyDiagnostics.noIssues') }}
                </span>
              </TableCell>

              <TableCell class="px-3 align-top py-3">
                <div
                  v-if="item.last_diagnostic"
                  class="space-y-1 min-w-0"
                >
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="text-sm text-foreground break-words">
                      {{ formatDiagnosticReasonLabel(item.last_diagnostic) }}
                    </span>
                    <Badge
                      v-if="item.last_diagnostic.http_status"
                      variant="secondary"
                      class="h-5 px-1.5 font-mono text-[11px] tabular-nums"
                    >
                      HTTP {{ item.last_diagnostic.http_status }}
                    </Badge>
                  </div>
                  <div class="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground font-mono">
                    <span>{{ item.last_diagnostic.reason_code }}</span>
                    <span
                      v-if="item.last_diagnostic.upstream_code"
                      class="rounded bg-muted px-1.5 py-0.5 text-foreground/80 break-all"
                    >
                      {{ item.last_diagnostic.upstream_code }}
                    </span>
                  </div>
                </div>
                <span
                  v-else
                  class="text-xs text-muted-foreground"
                >
                  —
                </span>

                <!-- 行内连通性直测结果 -->
                <div
                  v-if="testResultsByKeyId[item.key_id]"
                  class="mt-2 rounded-md border px-2.5 py-1.5 text-xs"
                  :class="
                    testResultsByKeyId[item.key_id].testing
                      ? 'border-border/60 bg-muted/30 text-muted-foreground'
                      : testResultsByKeyId[item.key_id].status === 'success'
                        ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                        : 'border-destructive/30 bg-destructive/10 text-destructive'
                  "
                  :data-testid="`key-diagnostic-test-result-${item.key_id}`"
                >
                  <div class="flex flex-wrap items-center gap-2">
                    <span class="font-medium">
                      {{
                        testResultsByKeyId[item.key_id].testing
                          ? t('providers.keyDiagnostics.testRunning')
                          : testResultsByKeyId[item.key_id].status === 'success'
                            ? t('providers.keyDiagnostics.testPassed')
                            : t('providers.keyDiagnostics.testFailed')
                      }}
                    </span>
                    <span
                      v-if="testResultsByKeyId[item.key_id].modelName"
                      class="font-mono text-[11px] opacity-90"
                    >
                      {{ testResultsByKeyId[item.key_id].modelName }}
                    </span>
                    <span
                      v-if="testResultsByKeyId[item.key_id].statusCode"
                      class="font-mono text-[11px] tabular-nums"
                    >
                      HTTP {{ testResultsByKeyId[item.key_id].statusCode }}
                    </span>
                    <span
                      v-if="testResultsByKeyId[item.key_id].latencyMs !== null"
                      class="font-mono text-[11px] tabular-nums"
                    >
                      {{ testResultsByKeyId[item.key_id].latencyMs }}ms
                    </span>
                  </div>
                  <p
                    v-if="testResultsByKeyId[item.key_id].errorMessage"
                    class="mt-0.5 break-words opacity-90"
                  >
                    {{ testResultsByKeyId[item.key_id].errorMessage }}
                  </p>
                </div>
              </TableCell>

              <TableCell class="px-3 align-top py-3">
                <div
                  v-if="item.last_diagnostic"
                  class="space-y-0.5 text-xs min-w-0"
                >
                  <div
                    class="font-mono text-foreground truncate"
                    :title="item.last_diagnostic.model || ''"
                  >
                    {{ item.last_diagnostic.model || '—' }}
                  </div>
                  <div
                    v-if="item.last_diagnostic.request_id"
                    class="font-mono text-[11px] text-muted-foreground truncate"
                    :title="item.last_diagnostic.request_id"
                  >
                    {{ item.last_diagnostic.request_id }}
                  </div>
                  <div
                    v-if="item.last_diagnostic.api_format"
                    class="text-[11px] text-muted-foreground truncate"
                  >
                    {{ item.last_diagnostic.api_format }}
                  </div>
                </div>
                <span
                  v-else
                  class="text-xs text-muted-foreground"
                >
                  —
                </span>
              </TableCell>

              <TableCell class="px-2 align-top py-3 text-right">
                <div
                  v-if="item.last_diagnostic"
                  class="font-mono text-[11px] leading-4 text-muted-foreground tabular-nums"
                  :title="formatDiagnosticTimestamp(item.last_diagnostic.observed_at_ms)"
                >
                  <div>{{ formatDiagnosticTimestamp(item.last_diagnostic.observed_at_ms).slice(0, 10) }}</div>
                  <div>{{ formatDiagnosticTimestamp(item.last_diagnostic.observed_at_ms).slice(11) }}</div>
                </div>
                <span
                  v-else
                  class="text-xs text-muted-foreground"
                >
                  —
                </span>
              </TableCell>

              <TableCell class="pl-2 pr-4 align-top py-3 text-right">
                <div class="inline-flex items-center justify-end gap-0.5 whitespace-nowrap">
                  <Button
                    variant="ghost"
                    size="sm"
                    class="h-7 px-2 text-xs gap-1"
                    :disabled="Boolean(testResultsByKeyId[item.key_id]?.testing)"
                    :data-testid="`key-diagnostic-test-${item.key_id}`"
                    @click="handleTestKey(item)"
                  >
                    <Play class="h-3 w-3" />
                    <span>{{ t('providers.keyDiagnostics.actionTest') }}</span>
                  </Button>
                  <Button
                    v-if="item.last_diagnostic"
                    variant="ghost"
                    size="sm"
                    class="h-7 px-1.5 text-xs text-muted-foreground hover:text-destructive"
                    :disabled="Boolean(clearingKeyIds[item.key_id])"
                    :data-testid="`key-diagnostic-clear-${item.key_id}`"
                    @click="handleClearSingle(item)"
                  >
                    {{ t('providers.keyDiagnostics.actionClear') }}
                  </Button>
                </div>
              </TableCell>
            </TableRow>
          </TableBody>
        </Table>
      </div>

      <!-- 窄屏卡片列表 -->
      <div
        v-if="items.length > 0 && !error"
        class="divide-y divide-border/60 lg:hidden"
      >
        <div
          v-for="item in items"
          :key="`mobile-${item.key_id}`"
          class="space-y-2.5 px-4 py-3.5"
        >
          <div class="flex items-start justify-between gap-2">
            <div class="flex items-start gap-2.5 min-w-0">
              <Checkbox
                class="mt-0.5"
                :checked="selectedKeyIds.includes(item.key_id)"
                :disabled="item.last_diagnostic === null"
                @update:checked="toggleSelectKey(item.key_id, $event)"
              />
              <div class="min-w-0">
                <div class="text-sm font-medium text-foreground truncate">
                  {{ item.key_name || item.key_id }}
                </div>
                <div class="text-xs text-muted-foreground truncate">
                  {{ item.provider_name }} · {{ item.key_id }}
                </div>
              </div>
            </div>
            <Badge
              v-if="item.last_diagnostic"
              variant="outline"
              class="shrink-0 font-normal text-xs"
              :class="getDiagnosticKindBadgeClass(item.last_diagnostic.kind)"
            >
              {{ formatDiagnosticKindLabel(item.last_diagnostic.kind) }}
            </Badge>
          </div>

          <div
            v-if="item.last_diagnostic"
            class="space-y-1 pl-6 text-xs"
          >
            <div class="flex flex-wrap items-center gap-1.5 text-sm text-foreground">
              <span>{{ formatDiagnosticReasonLabel(item.last_diagnostic) }}</span>
              <Badge
                v-if="item.last_diagnostic.http_status"
                variant="secondary"
                class="h-5 px-1.5 font-mono text-[11px] tabular-nums"
              >
                HTTP {{ item.last_diagnostic.http_status }}
              </Badge>
            </div>
            <div class="flex flex-wrap items-center gap-2 text-muted-foreground font-mono">
              <span v-if="item.last_diagnostic.upstream_code">
                {{ item.last_diagnostic.upstream_code }}
              </span>
              <span v-if="item.last_diagnostic.model">
                {{ item.last_diagnostic.model }}
              </span>
              <span class="tabular-nums">
                {{ formatDiagnosticTimestamp(item.last_diagnostic.observed_at_ms) }}
              </span>
            </div>
          </div>

          <div
            v-if="testResultsByKeyId[item.key_id]"
            class="ml-6 rounded-md border px-2.5 py-1.5 text-xs"
            :class="
              testResultsByKeyId[item.key_id].status === 'success'
                ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                : 'border-destructive/30 bg-destructive/10 text-destructive'
            "
          >
            {{
              testResultsByKeyId[item.key_id].testing
                ? t('providers.keyDiagnostics.testRunning')
                : testResultsByKeyId[item.key_id].status === 'success'
                  ? t('providers.keyDiagnostics.testPassedWithLatency', { latency: testResultsByKeyId[item.key_id].latencyMs ?? 0 })
                  : (testResultsByKeyId[item.key_id].errorMessage || t('providers.keyDiagnostics.testFailed'))
            }}
          </div>

          <div class="flex items-center justify-end gap-2 pl-6">
            <Button
              variant="outline"
              size="sm"
              class="h-7 px-2.5 text-xs gap-1"
              :disabled="Boolean(testResultsByKeyId[item.key_id]?.testing)"
              @click="handleTestKey(item)"
            >
              <Play class="h-3 w-3" />
              <span>{{ t('providers.keyDiagnostics.actionTest') }}</span>
            </Button>
            <Button
              v-if="item.last_diagnostic"
              variant="ghost"
              size="sm"
              class="h-7 px-2.5 text-xs text-muted-foreground hover:text-destructive"
              :disabled="Boolean(clearingKeyIds[item.key_id])"
              @click="handleClearSingle(item)"
            >
              {{ t('providers.keyDiagnostics.actionClear') }}
            </Button>
          </div>
        </div>
      </div>

      <!-- 分页 -->
      <Pagination
        v-if="total > 0"
        :current="page"
        :total="total"
        :page-size="pageSize"
        :page-size-options="[20, 50, 100, 200]"
        @update:current="handlePageChange"
        @update:page-size="handlePageSizeChange"
      />
    </Card>
  </div>
</template>

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted } from 'vue'
import { useRouter } from 'vue-router'
import { AlertCircle, ArrowLeft, CheckCircle2, Play } from 'lucide-vue-next'
import Badge from '@/components/ui/badge.vue'
import Button from '@/components/ui/button.vue'
import Card from '@/components/ui/card.vue'
import Checkbox from '@/components/ui/checkbox.vue'
import Pagination from '@/components/ui/pagination.vue'
import Table from '@/components/ui/table.vue'
import TableBody from '@/components/ui/table-body.vue'
import TableCell from '@/components/ui/table-cell.vue'
import TableHead from '@/components/ui/table-head.vue'
import TableHeader from '@/components/ui/table-header.vue'
import TableRow from '@/components/ui/table-row.vue'
import type { ProviderKeyDiagnosticItem } from '@/api/endpoints/providers'
import KeyDiagnosticsToolbar from '@/features/providers/components/KeyDiagnosticsToolbar.vue'
import { useProviderKeyDiagnostics } from '@/features/providers/composables/useProviderKeyDiagnostics'
import {
  formatDiagnosticKindLabel,
  formatDiagnosticReasonLabel,
  formatDiagnosticTimestamp,
  getDiagnosticKindBadgeClass,
} from '@/features/providers/utils/keyDiagnostics'
import { useToast } from '@/composables/useToast'
import { parseApiError } from '@/utils/errorParser'
import { useI18n } from '@/i18n'

const router = useRouter()
const toast = useToast()
const { t } = useI18n()

const {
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
} = useProviderKeyDiagnostics()

let searchDebounceTimer: ReturnType<typeof setTimeout> | null = null

const emptyTitle = computed(() => {
  if (hasActiveFilters.value) {
    return '没有匹配的 Key 诊断记录'
  }
  return view.value === 'issues' ? '当前没有异常 Key 诊断记录' : '暂无上游 Key'
})

const emptyDescription = computed(() => {
  if (hasActiveFilters.value) {
    return '可以放宽提供商、模型或关键词筛选条件后重试'
  }
  return view.value === 'issues'
    ? '真实业务请求触发上游错误、执行异常或 Key 级调度跳过后会自动记录在此'
    : '请先在提供商管理中添加上游 Key'
})

function scheduleFilterReload() {
  if (searchDebounceTimer) {
    clearTimeout(searchDebounceTimer)
  }
  searchDebounceTimer = setTimeout(() => {
    page.value = 1
    void loadDiagnostics()
  }, 250)
}

function handleProviderChange(nextProviderId: string) {
  providerId.value = nextProviderId
  page.value = 1
  void loadDiagnostics()
}

function handleModelInput(nextModel: string) {
  model.value = nextModel
  scheduleFilterReload()
}

function handleSearchInput(nextSearch: string) {
  search.value = nextSearch
  scheduleFilterReload()
}

function triggerImmediateSearch() {
  if (searchDebounceTimer) {
    clearTimeout(searchDebounceTimer)
    searchDebounceTimer = null
  }
  page.value = 1
  void loadDiagnostics()
}

function handlePageChange(nextPage: number) {
  page.value = nextPage
  void loadDiagnostics()
}

function handlePageSizeChange(nextPageSize: number) {
  pageSize.value = nextPageSize
  page.value = 1
  void loadDiagnostics()
}

async function handleClearSingle(item: ProviderKeyDiagnosticItem) {
  try {
    const result = await clearKeys([item.key_id])
    toast.success(result.message || '已清除诊断记录')
  } catch (err: unknown) {
    toast.error(parseApiError(err, '清除诊断记录失败'))
  }
}

async function handleBatchClear() {
  const targets = selectedClearableKeyIds.value
  if (targets.length === 0) return
  try {
    const result = await clearKeys(targets)
    toast.success(result.message || `已清除 ${result.cleared} 条诊断记录`)
  } catch (err: unknown) {
    toast.error(parseApiError(err, '批量清除诊断记录失败'))
  }
}

async function handleTestKey(item: ProviderKeyDiagnosticItem) {
  await testKeyConnectivity(item)
}

onMounted(() => {
  void Promise.all([loadProviderOptions(), loadDiagnostics()])
})

onBeforeUnmount(() => {
  if (searchDebounceTimer) {
    clearTimeout(searchDebounceTimer)
  }
})
</script>
