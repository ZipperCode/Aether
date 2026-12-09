<template>
  <div class="px-4 sm:px-6 py-3 sm:py-3.5 border-b border-border/50">
    <div class="flex flex-col sm:flex-row sm:items-center sm:justify-between gap-3 sm:gap-4">
      <!-- 左侧：标题 -->
      <div class="flex shrink-0 items-center gap-2">
        <Button
          v-if="policyPanelCollapsed !== undefined"
          variant="ghost"
          size="icon"
          class="-ml-2 h-8 w-8 shrink-0"
          :class="policyPanelCollapsed ? 'text-muted-foreground' : 'text-primary'"
          :title="policyPanelCollapsed ? t('ui.expandPolicyGroups') : t('ui.collapsePolicyGroups')"
          :aria-label="policyPanelCollapsed ? t('ui.expandPolicyGroups') : t('ui.collapsePolicyGroups')"
          :aria-expanded="!policyPanelCollapsed"
          aria-controls="provider-policy-editor"
          @click="$emit('togglePolicyPanel')"
        >
          <SlidersHorizontal class="h-4 w-4" />
        </Button>
        <h3 class="text-sm sm:text-base font-semibold text-foreground">
          {{ t('ui.providerManagement') }}
        </h3>
      </div>

      <!-- 右侧：操作区 -->
      <div class="flex flex-wrap items-center gap-2">
        <!-- 搜索框 -->
        <div class="relative">
          <Search class="absolute left-2.5 top-1/2 -translate-y-1/2 h-3.5 w-3.5 text-muted-foreground/70 z-10 pointer-events-none" />
          <Input
            id="provider-search"
            :model-value="searchQuery"
            type="text"
            :placeholder="t('ui.searchProviders')"
            class="w-32 sm:w-44 pl-8 pr-3 h-8 text-sm bg-muted/30 border-border/50 focus:border-primary/50 transition-colors"
            @update:model-value="$emit('update:searchQuery', $event)"
          />
        </div>


        <div
          class="grid w-full gap-2 sm:contents"
          :class="mobileGridColsClass"
          data-testid="provider-mobile-filters"
        >
          <!-- 状态筛选 -->
          <div
            v-if="statusFilters && statusFilters.length > 0"
            class="min-w-0 xl:hidden"
          >
            <Select
              :model-value="filterStatus"
              @update:model-value="$emit('update:filterStatus', $event)"
            >
              <SelectTrigger class="h-8 w-full border-border/60 px-2 text-xs sm:w-28 sm:px-4">
                <SelectValue :placeholder="t('ui.allStatuses')" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem
                  v-for="status in statusFilters"
                  :key="status.value"
                  :value="status.value"
                >
                  {{ status.label }}
                </SelectItem>
              </SelectContent>
            </Select>
          </div>

          <!-- API 格式筛选 -->
          <div class="min-w-0 xl:hidden">
            <Select
              :model-value="filterApiFormat"
              @update:model-value="$emit('update:filterApiFormat', $event)"
            >
              <SelectTrigger class="h-8 w-full border-border/60 px-2 text-xs sm:w-28 sm:px-4">
                <SelectValue :placeholder="t('ui.allFormats')" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem
                  v-for="fmt in apiFormatFilters"
                  :key="fmt.value"
                  :value="fmt.value"
                >
                  {{ fmt.label }}
                </SelectItem>
              </SelectContent>
            </Select>
          </div>

          <!-- 模型筛选 -->
          <div
            v-if="showModelFilter !== false"
            class="min-w-0 xl:hidden"
          >
            <Select
              :model-value="filterModel"
              @update:model-value="$emit('update:filterModel', $event)"
            >
              <SelectTrigger class="h-8 w-full border-border/60 px-2 text-xs sm:w-36 sm:px-4">
                <SelectValue :placeholder="t('ui.allModels')" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem
                  v-for="model in modelFilters"
                  :key="model.value"
                  :value="model.value"
                >
                  {{ model.label }}
                </SelectItem>
              </SelectContent>
            </Select>
          </div>
        </div>

        <!-- 重置筛选 -->
        <Button
          v-if="hasActiveFilters"
          variant="ghost"
          size="icon"
          class="h-8 w-8"
          :title="t('ui.resetFilters')"
          @click="$emit('resetFilters')"
        >
          <FilterX class="w-3.5 h-3.5" />
        </Button>

        <div class="hidden sm:block h-4 w-px bg-border" />

        <!-- 操作按钮 -->
        <Button
          variant="ghost"
          size="sm"
          class="h-8 gap-1.5 px-2 text-xs text-muted-foreground hover:text-foreground"
          :title="t('providers.keyDiagnostics.title')"
          :aria-label="t('providers.keyDiagnostics.title')"
          data-testid="open-key-diagnostics-btn"
          @click="$emit('openKeyDiagnostics')"
        >
          <Stethoscope class="w-3.5 h-3.5" />
          <span class="hidden sm:inline">{{ t('providers.keyDiagnostics.title') }}</span>
        </Button>
        <Button
          variant="ghost"
          size="icon"
          class="h-8 w-8"
          :title="t('ui.batchProcessProviders')"
          :disabled="loading"
          @click="$emit('batchProcess')"
        >
          <Users class="w-3.5 h-3.5" />
        </Button>
        <Button
          variant="ghost"
          size="icon"
          class="h-8 w-8"
          :title="t('ui.addProvider')"
          @click="$emit('addProvider')"
        >
          <Plus class="w-3.5 h-3.5" />
        </Button>
        <RefreshButton
          :loading="loading"
          @click="$emit('refresh')"
        />
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue'
import { Search, Plus, FilterX, SlidersHorizontal, Stethoscope, Users } from 'lucide-vue-next'
import Button from '@/components/ui/button.vue'
import Input from '@/components/ui/input.vue'
import Select from '@/components/ui/select.vue'
import SelectTrigger from '@/components/ui/select-trigger.vue'
import SelectValue from '@/components/ui/select-value.vue'
import SelectContent from '@/components/ui/select-content.vue'
import SelectItem from '@/components/ui/select-item.vue'
import RefreshButton from '@/components/ui/refresh-button.vue'
import type { FilterOption } from '@/features/providers/composables/useProviderFilters'
import { useI18n } from '@/i18n'

const props = withDefaults(defineProps<{
  policyPanelCollapsed?: boolean
  searchQuery: string
  filterStatus?: string
  filterApiFormat: string
  showModelFilter?: boolean
  filterModel: string
  statusFilters?: FilterOption[]
  apiFormatFilters: FilterOption[]
  modelFilters: FilterOption[]
  hasActiveFilters: boolean
  loading: boolean
  cardView?: boolean
  priorityModeLabel?: string
}>(), {
  showModelFilter: true,
  policyPanelCollapsed: undefined,
  filterStatus: '',
  statusFilters: () => [],
  cardView: false,
})

defineEmits<{
  'togglePolicyPanel': []
  'update:searchQuery': [value: string]
  'update:filterStatus': [value: string]
  'update:filterApiFormat': [value: string]
  'update:filterModel': [value: string]
  'resetFilters': []
  'openKeyDiagnostics': []
  'batchProcess': []
  'addProvider': []
  'refresh': []
  'toggleView': []
}>()

const { t } = useI18n()

const mobileGridColsClass = computed(() => {
  let count = 1
  if (props.statusFilters && props.statusFilters.length > 0) count++
  if (props.showModelFilter !== false) count++
  if (count === 3) return 'grid-cols-3'
  if (count === 2) return 'grid-cols-2'
  return 'grid-cols-1'
})
</script>
