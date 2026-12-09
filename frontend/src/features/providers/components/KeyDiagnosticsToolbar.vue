<template>
  <div class="px-4 sm:px-5 py-3 border-b border-border/50">
    <div class="flex flex-col gap-2.5 lg:flex-row lg:items-center lg:justify-between">
      <!-- 左侧：视图切换 -->
      <div class="flex items-center gap-2.5 shrink-0">
        <div
          class="inline-flex items-center rounded-lg border border-border/60 bg-muted/30 p-0.5 shrink-0"
          role="tablist"
          :aria-label="t('providers.keyDiagnostics.viewSwitchAria')"
        >
          <button
            type="button"
            role="tab"
            :aria-selected="view === 'issues'"
            data-testid="key-diagnostics-view-issues"
            class="rounded-md px-2.5 py-1 text-xs font-medium whitespace-nowrap transition-colors"
            :class="
              view === 'issues'
                ? 'bg-background text-foreground shadow-sm'
                : 'text-muted-foreground hover:text-foreground'
            "
            @click="$emit('update:view', 'issues')"
          >
            {{ t('providers.keyDiagnostics.viewIssues') }}
          </button>
          <button
            type="button"
            role="tab"
            :aria-selected="view === 'all'"
            data-testid="key-diagnostics-view-all"
            class="rounded-md px-2.5 py-1 text-xs font-medium whitespace-nowrap transition-colors"
            :class="
              view === 'all'
                ? 'bg-background text-foreground shadow-sm'
                : 'text-muted-foreground hover:text-foreground'
            "
            @click="$emit('update:view', 'all')"
          >
            {{ t('providers.keyDiagnostics.viewAll') }}
          </button>
        </div>

        <span class="text-xs text-muted-foreground tabular-nums whitespace-nowrap">
          {{ t('providers.keyDiagnostics.totalCount', { total }) }}
        </span>
      </div>

      <!-- 右侧：筛选与批量操作 -->
      <div class="flex flex-wrap items-center gap-1.5 lg:flex-nowrap">
        <div class="w-36 lg:w-32 shrink-0">
          <Select
            :model-value="providerId"
            @update:model-value="$emit('update:providerId', $event)"
          >
            <SelectTrigger
              class="h-8 border-border/60 bg-muted/30 px-2 text-xs"
              :aria-label="t('providers.keyDiagnostics.providerFilterAria')"
              data-testid="key-diagnostics-provider-filter"
            >
              <SelectValue :placeholder="t('providers.keyDiagnostics.allProviders')" />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="all">
                {{ t('providers.keyDiagnostics.allProviders') }}
              </SelectItem>
              <SelectItem
                v-for="provider in providerOptions"
                :key="provider.id"
                :value="provider.id"
              >
                {{ provider.name }}
              </SelectItem>
            </SelectContent>
          </Select>
        </div>

        <div class="relative shrink-0">
          <Input
            :model-value="model"
            type="text"
            :placeholder="t('providers.keyDiagnostics.modelPlaceholder')"
            data-testid="key-diagnostics-model-input"
            class="w-32 lg:w-28 h-8 text-xs bg-muted/30 border-border/50 focus:border-primary/50"
            @update:model-value="$emit('update:model', String($event))"
            @keydown.enter="$emit('search')"
          />
        </div>

        <div class="relative min-w-0 flex-1 sm:flex-initial">
          <Search class="absolute left-2.5 top-1/2 -translate-y-1/2 h-3.5 w-3.5 text-muted-foreground/70 pointer-events-none" />
          <Input
            :model-value="search"
            type="text"
            :placeholder="t('providers.keyDiagnostics.searchPlaceholder')"
            data-testid="key-diagnostics-search-input"
            class="w-full sm:w-44 lg:w-40 xl:w-48 pl-8 pr-2.5 h-8 text-xs bg-muted/30 border-border/50 focus:border-primary/50"
            @update:model-value="$emit('update:search', String($event))"
            @keydown.enter="$emit('search')"
          />
        </div>

        <Button
          v-if="hasActiveFilters"
          variant="ghost"
          size="icon"
          class="h-8 w-8 shrink-0"
          :title="t('ui.resetFilters')"
          :aria-label="t('ui.resetFilters')"
          data-testid="key-diagnostics-reset-filters"
          @click="$emit('resetFilters')"
        >
          <FilterX class="h-3.5 w-3.5" />
        </Button>

        <div class="hidden sm:block h-4 w-px bg-border shrink-0" />

        <Button
          variant="outline"
          size="sm"
          class="h-8 gap-1.5 px-2.5 text-xs whitespace-nowrap shrink-0"
          :disabled="selectedCount === 0 || batchClearing || loading"
          data-testid="key-diagnostics-batch-clear"
          @click="$emit('batchClear')"
        >
          <Trash2 class="h-3.5 w-3.5" />
          <span>{{ selectedCount > 0 ? t('providers.keyDiagnostics.clearSelectedWithCount', { count: selectedCount }) : t('providers.keyDiagnostics.clearSelected') }}</span>
        </Button>

        <RefreshButton
          class="shrink-0"
          :loading="loading"
          @click="$emit('refresh')"
        />
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { FilterX, Search, Trash2 } from 'lucide-vue-next'
import Button from '@/components/ui/button.vue'
import Input from '@/components/ui/input.vue'
import RefreshButton from '@/components/ui/refresh-button.vue'
import Select from '@/components/ui/select.vue'
import SelectContent from '@/components/ui/select-content.vue'
import SelectItem from '@/components/ui/select-item.vue'
import SelectTrigger from '@/components/ui/select-trigger.vue'
import SelectValue from '@/components/ui/select-value.vue'
import type { ProviderKeyDiagnosticsView } from '@/api/endpoints/providers'
import type { KeyDiagnosticProviderOption } from '../composables/useProviderKeyDiagnostics'
import { useI18n } from '@/i18n'
defineProps<{
  view: ProviderKeyDiagnosticsView
  total: number
  providerId: string
  providerOptions: KeyDiagnosticProviderOption[]
  model: string
  search: string
  hasActiveFilters: boolean
  selectedCount: number
  batchClearing: boolean
  loading: boolean
}>()

defineEmits<{
  'update:view': [value: ProviderKeyDiagnosticsView]
  'update:providerId': [value: string]
  'update:model': [value: string]
  'update:search': [value: string]
  'search': []
  'resetFilters': []
  'batchClear': []
  'refresh': []
}>()

const { t } = useI18n()
</script>
