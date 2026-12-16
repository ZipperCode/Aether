<template>
  <Dialog
    :model-value="internalOpen"
    :title="isEditMode ? t('ui.editProvider') : t('guide.nav.concepts.addProvider')"
    :description="isEditMode ? t('ui.updateProviderConfigurationApiEndpointsAndKeysAreManagedSeparately') : t('ui.createANewProviderConfigurationYouCanAddApiEndpoints')"
    :icon="isEditMode ? SquarePen : Server"
    size="xl"
    @update:model-value="handleDialogUpdate"
  >
    <form
      class="space-y-5"
      @submit.prevent="handleSubmit"
    >
      <p
        v-if="!isEditMode && routingGroupId"
        class="rounded-lg bg-muted/40 px-3 py-2 text-sm text-muted-foreground"
      >
        {{ t('ui.theNewProviderIsEnabledOnlyIn') }}{{ routingGroupName || t('ui.theCurrentPolicyGroup') }}{{ t('ui.andIsDisabledByDefaultInOtherPolicyGroups') }}
      </p>
      <!-- 基本信息 -->
      <div class="space-y-3">
        <h3 class="text-sm font-medium border-b pb-2">
          {{ t('ui.basicInformation') }}
        </h3>

        <div class="space-y-1.5">
          <Label for="name">{{ t('ui.name') }}</Label>
          <Input
            id="name"
            v-model="form.name"
            :placeholder="t('ui.exampleOpenaiPrimaryAccount')"
          />
        </div>

        <div class="grid grid-cols-1 sm:grid-cols-2 gap-4">
          <div class="space-y-1.5">
            <Label>{{ t('ui.providerType1103e74') }}</Label>
            <Select
              v-model="form.provider_type"
              :disabled="isEditMode && !canConvertProvider"
            >
              <SelectTrigger>
                <SelectValue :placeholder="t('ui.selectda590a8')" />
              </SelectTrigger>
              <SelectContent>
                <!-- 新建模式：允许自定义及各反代类型 -->
                <template v-if="!isEditMode">
                  <SelectItem value="custom">
                    {{ t('ui.custom4eafa9e') }}
                  </SelectItem>
                  <SelectItem value="deepseek">
                    DeepSeek
                  </SelectItem>
                  <SelectItem value="openrouter">
                    OpenRouter
                  </SelectItem>
                  <SelectItem value="moonshot">
                    Moonshot
                  </SelectItem>
                  <SelectItem value="kimi_coding">
                    Kimi Coding Plan
                  </SelectItem>
                  <SelectItem value="siliconflow">
                    SiliconFlow
                  </SelectItem>
                  <SelectItem value="zhipu">
                    {{ t('providers.local.zhipuGLM') }}
                  </SelectItem>
                  <SelectItem value="zai">
                    Z.ai
                  </SelectItem>
                  <SelectItem value="minimax">
                    MiniMax
                  </SelectItem>
                  <SelectItem value="vertex_ai">
                    Vertex AI
                  </SelectItem>
                  <SelectItem value="claude_code">
                    {{ t('ui.claudeCodeExperimentalFeature') }}
                  </SelectItem>
                  <SelectItem value="codex">
                    Codex
                  </SelectItem>
                  <SelectItem value="chatgpt_web">
                    ChatGPT Web
                  </SelectItem>
                  <SelectItem value="gemini_cli">
                    Gemini CLI
                  </SelectItem>
                  <SelectItem value="grok">
                    Grok
                  </SelectItem>
                  <SelectItem value="nous">
                    Nous
                  </SelectItem>
                  <SelectItem value="xai">
                    xAI
                  </SelectItem>
                  <SelectItem value="kiro">
                    Kiro
                  </SelectItem>
                  <SelectItem value="windsurf">
                    Windsurf
                  </SelectItem>
                  <SelectItem value="antigravity">
                    Antigravity
                  </SelectItem>
                </template>
                <!-- 编辑模式：显示所有类型（兼容已有数据） -->
                <template v-else>
                  <SelectItem value="custom">
                    {{ t('ui.custom4eafa9e') }}
                  </SelectItem>
                  <SelectItem value="deepseek">
                    DeepSeek
                  </SelectItem>
                  <SelectItem value="openrouter">
                    OpenRouter
                  </SelectItem>
                  <SelectItem value="moonshot">
                    Moonshot
                  </SelectItem>
                  <SelectItem value="kimi_coding">
                    Kimi Coding Plan
                  </SelectItem>
                  <SelectItem value="siliconflow">
                    SiliconFlow
                  </SelectItem>
                  <SelectItem value="zhipu">
                    {{ t('providers.local.zhipuGLM') }}
                  </SelectItem>
                  <SelectItem value="zai">
                    Z.ai
                  </SelectItem>
                  <SelectItem value="minimax">
                    MiniMax
                  </SelectItem>
                  <SelectItem value="vertex_ai">
                    Vertex AI
                  </SelectItem>
                  <SelectItem value="claude_code">
                    {{ t('ui.claudeCodeExperimentalFeature') }}
                  </SelectItem>
                  <SelectItem value="codex">
                    Codex
                  </SelectItem>
                  <SelectItem value="chatgpt_web">
                    ChatGPT Web
                  </SelectItem>
                  <SelectItem value="gemini_cli">
                    Gemini CLI
                  </SelectItem>
                  <SelectItem value="grok">
                    Grok
                  </SelectItem>
                  <SelectItem value="nous">
                    Nous
                  </SelectItem>
                  <SelectItem value="xai">
                    xAI
                  </SelectItem>
                  <SelectItem value="kiro">
                    Kiro
                  </SelectItem>
                  <SelectItem value="windsurf">
                    Windsurf
                  </SelectItem>
                  <SelectItem value="antigravity">
                    Antigravity
                  </SelectItem>
                </template>
              </SelectContent>
            </Select>
            <p
              v-if="!isEditMode && fixedProviderTypes.has(form.provider_type)"
              class="text-xs text-muted-foreground"
            >
              {{ t('ui.reverseProxyProvidersUseFixedEndpointsThatCannotBeModified') }}
            </p>
            <p
              v-else-if="canConvertProvider"
              class="text-xs text-amber-600 dark:text-amber-400"
            >
              {{ t('providers.local.conversionPreservesEndpointsKeys') }}
            </p>
          </div>
          <div class="space-y-1.5">
            <Label for="website">{{ t('ui.websiteUrl') }}</Label>
            <Input
              id="website"
              v-model="form.website"
              :placeholder="t('ui.httpsExampleComOptional')"
            />
          </div>
        </div>
      </div>

      <!-- 请求配置 -->
      <div class="space-y-3">
        <h3 class="text-sm font-medium border-b pb-2">
          {{ t('ui.requestConfig') }}
        </h3>

        <!-- 超时配置 -->
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-4">
          <div class="space-y-1.5">
            <Label>
              {{ t('ui.streamingFirstByteTimeouta94bd47') }}
              <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              :model-value="form.stream_first_byte_timeout ?? ''"
              type="number"
              min="1"
              max="300"
              step="1"
              placeholder="30"
              @update:model-value="(v) => form.stream_first_byte_timeout = parseNumberInput(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>
              {{ t('ui.nonStreamingRequestTimeoutc0f0f63') }}
              <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              :model-value="form.request_timeout ?? ''"
              type="number"
              min="1"
              max="1200"
              step="1"
              placeholder="300"
              @update:model-value="(v) => form.request_timeout = parseNumberInput(v)"
            />
          </div>
        </div>

        <!-- 提供商内转移限制 -->
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-4">
          <div class="min-w-0 space-y-1.5">
            <Label
              for="max-transfer-count"
              class="text-xs sm:text-sm"
            >
              {{ t('ui.maxTransfers') }}
            </Label>
            <Input
              id="max-transfer-count"
              :model-value="form.max_transfer_count === 0 ? '' : form.max_transfer_count"
              type="number"
              min="0"
              step="1"
              :placeholder="t('ui.0Unlimited5eb4cbb')"
              @update:model-value="(v) => form.max_transfer_count = parseNumberInput(v, { min: 0 }) ?? 0"
            />
          </div>
          <div class="min-w-0 space-y-1.5">
            <Label
              for="max-transfer-timeout-seconds"
              class="text-xs sm:text-sm"
            >
              {{ t('ui.maxTransferTimeout') }}
              <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              id="max-transfer-timeout-seconds"
              :model-value="form.max_transfer_timeout_seconds === 0 ? '' : form.max_transfer_timeout_seconds"
              type="number"
              min="0"
              step="1"
              :placeholder="t('ui.0Unlimited5eb4cbb')"
              @update:model-value="(v) => form.max_transfer_timeout_seconds = parseNumberInput(v, { min: 0 }) ?? 0"
            />
          </div>
        </div>
      </div>

      <!-- 功能开关 -->
      <div class="space-y-3">
        <h3 class="text-sm font-medium border-b pb-2">
          {{ t('ui.featureToggles') }}
        </h3>

        <div class="flex items-center justify-between p-3 border rounded-lg bg-muted/50">
          <div class="space-y-0.5">
            <span class="text-sm font-medium">{{ t('ui.poolSchedulingMode') }}</span>
            <p class="text-xs text-muted-foreground">
              {{ t('ui.whenEnabledThisProviderSKeysAreScheduledByThe') }}
            </p>
          </div>
          <Switch
            :model-value="form.pool_mode_enabled"
            @update:model-value="(v: boolean) => form.pool_mode_enabled = v"
          />
        </div>

        <div
          v-if="form.provider_type === 'kiro'"
          class="flex items-center justify-between p-3 border rounded-lg bg-muted/50"
        >
          <div class="space-y-0.5">
            <span class="text-sm font-medium">{{ t('ui.simulatedCacheMode') }}</span>
            <p class="text-xs text-muted-foreground leading-relaxed">
              {{ t('ui.whenEnabledOnlyKiroRequestsSimulatePromptCacheReadWrite') }}
            </p>
          </div>
          <Switch
            :model-value="form.kiro_simulated_cache_enabled"
            @update:model-value="(v: boolean) => form.kiro_simulated_cache_enabled = v"
          />
        </div>

        <div
          v-if="form.provider_type === 'codex'"
          class="flex items-center justify-between gap-4 p-3 border rounded-lg bg-muted/50"
          data-testid="codex-fingerprint-convergence-setting"
        >
          <div class="space-y-0.5">
            <div class="flex items-center gap-1">
              <Label
                for="codex-fingerprint-convergence"
                class="text-sm font-medium"
              >
                {{ t('ui.codexFingerprintConvergenceRecommended') }}
              </Label>
              <HelpHint
                :label="t('ui.codexFingerprintConvergenceRecommended')"
                :text="t('ui.whenEnabledAetherGeneratesAndWritesConsistentIdentifiersForOutbound')"
              />
            </div>
            <p class="text-xs text-muted-foreground leading-relaxed">
              {{ t('ui.useConsistentDeviceAndSessionIdentifiersForTheSameCodex') }}
            </p>
          </div>
          <Switch
            id="codex-fingerprint-convergence"
            :model-value="form.codex_fingerprint_convergence_enabled"
            :aria-label="t('ui.codexFingerprintConvergenceRecommended')"
            @update:model-value="(v: boolean) => form.codex_fingerprint_convergence_enabled = v"
          />
        </div>

        <div
          v-if="form.provider_type === 'codex'"
          class="flex items-center justify-between gap-4 p-3 border rounded-lg bg-muted/50"
          data-testid="codex-anonymize-workspaces-setting"
        >
          <div class="space-y-0.5">
            <div class="flex items-center gap-1">
              <Label
                for="codex-anonymize-workspaces"
                class="text-sm font-medium"
              >
                {{ t('ui.codexAnonymizeWorkspaces') }}
              </Label>
              <HelpHint
                :label="t('ui.codexAnonymizeWorkspaces')"
                :text="t('ui.codexAnonymizeWorkspacesHelp')"
              />
            </div>
            <p class="text-xs text-muted-foreground leading-relaxed">
              {{ t('ui.codexAnonymizeWorkspacesDesc') }}
            </p>
          </div>
          <Switch
            id="codex-anonymize-workspaces"
            :model-value="form.codex_anonymize_workspaces_enabled"
            :aria-label="t('ui.codexAnonymizeWorkspaces')"
            @update:model-value="(v: boolean) => form.codex_anonymize_workspaces_enabled = v"
          />
        </div>

        <div
          v-if="form.provider_type === 'codex'"
          class="space-y-3 p-3 border rounded-lg bg-muted/50"
          data-testid="codex-location-alignment-setting"
        >
          <div class="flex items-center justify-between gap-4">
            <div class="space-y-0.5">
              <Label
                for="codex-request-country-mode"
                class="text-sm font-medium"
              >
                {{ t('ui.codexRequestCountryMode') }}
              </Label>
              <p class="text-xs text-muted-foreground leading-relaxed">
                {{ t('ui.codexRequestCountryModeDesc') }}
              </p>
            </div>
            <Select
              :model-value="form.codex_request_country_mode"
              @update:model-value="(v) => form.codex_request_country_mode = String(v) as CodexRequestCountryMode"
            >
              <SelectTrigger
                id="codex-request-country-mode"
                class="w-44 shrink-0"
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="passthrough">
                  {{ t('ui.codexRequestCountryModePassthrough') }}
                </SelectItem>
                <SelectItem value="default_null">
                  {{ t('ui.codexRequestCountryModeDefaultNull') }}
                </SelectItem>
                <SelectItem value="follow_location">
                  {{ t('ui.codexRequestCountryModeFollowLocation') }}
                </SelectItem>
                <SelectItem value="custom">
                  {{ t('ui.codexRequestCountryModeCustom') }}
                </SelectItem>
              </SelectContent>
            </Select>
          </div>

          <div
            v-if="form.codex_request_country_mode === 'custom'"
            class="space-y-1.5"
          >
            <Label
              for="codex-request-country"
              class="text-xs font-medium"
            >
              {{ t('ui.codexRequestCountryCode') }}
            </Label>
            <Input
              id="codex-request-country"
              v-model="form.codex_request_country"
              placeholder="US"
              maxlength="2"
              class="w-28 uppercase"
            />
          </div>

          <div class="flex items-center justify-between gap-4 pt-2 border-t border-border/60">
            <div class="space-y-0.5">
              <Label
                for="codex-align-location-fields"
                class="text-sm font-medium"
              >
                {{ t('ui.codexAlignLocationFields') }}
              </Label>
              <p class="text-xs text-muted-foreground leading-relaxed">
                {{ t('ui.codexAlignLocationFieldsDesc') }}
              </p>
            </div>
            <Switch
              id="codex-align-location-fields"
              :model-value="form.codex_align_location_fields_enabled"
              :aria-label="t('ui.codexAlignLocationFields')"
              @update:model-value="(v: boolean) => form.codex_align_location_fields_enabled = v"
            />
          </div>

          <div
            v-if="form.codex_align_location_fields_enabled || form.codex_request_country_mode === 'follow_location'"
            class="space-y-2 pt-2 border-t border-border/60"
            data-testid="codex-location-fields"
          >
            <p class="text-xs font-medium text-muted-foreground">
              {{ t('ui.codexDefaultEgressLocation') }}
            </p>
            <div class="grid grid-cols-2 gap-3">
              <div class="space-y-1">
                <Label
                  for="codex-location-country"
                  class="text-xs"
                >
                  {{ t('ui.codexLocationCountry') }}
                </Label>
                <Input
                  id="codex-location-country"
                  v-model="form.codex_location_country"
                  placeholder="US"
                  maxlength="2"
                  class="uppercase"
                />
              </div>
              <div class="space-y-1">
                <Label
                  for="codex-location-region"
                  class="text-xs"
                >
                  {{ t('ui.codexLocationRegion') }}
                </Label>
                <Input
                  id="codex-location-region"
                  v-model="form.codex_location_region"
                  placeholder="Ohio"
                />
              </div>
              <div class="space-y-1">
                <Label
                  for="codex-location-city"
                  class="text-xs"
                >
                  {{ t('ui.codexLocationCity') }}
                </Label>
                <Input
                  id="codex-location-city"
                  v-model="form.codex_location_city"
                  placeholder="Piketon"
                />
              </div>
              <div class="space-y-1">
                <Label
                  for="codex-location-timezone"
                  class="text-xs"
                >
                  {{ t('ui.codexLocationTimezone') }}
                </Label>
                <Input
                  id="codex-location-timezone"
                  v-model="form.codex_location_timezone"
                  placeholder="America/New_York"
                />
              </div>
            </div>
          </div>
        </div>

        <div
          class="flex items-center justify-between p-3 border rounded-lg bg-muted/50"
          data-testid="responses-websocket-setting"
        >
          <div class="space-y-0.5">
            <Label
              for="responses-websocket-enabled"
              class="text-sm font-medium"
            >
              {{ t('ui.responsesWebsocketMode') }}
            </Label>
            <p class="text-xs text-muted-foreground leading-relaxed">
              {{ t('ui.allowThisProviderToHandleStandardResponsesApiWebsocketRequests') }}
            </p>
          </div>
          <Switch
            id="responses-websocket-enabled"
            :model-value="form.responses_websocket_enabled"
            :aria-label="t('ui.responsesWebsocketMode')"
            @update:model-value="(v: boolean) => form.responses_websocket_enabled = v"
          />
        </div>

        <div class="flex items-center justify-between gap-4 p-3 border rounded-lg bg-muted/50">
          <div class="space-y-0.5">
            <span class="text-sm font-medium">{{ t('ui.sensitiveInformationProtection') }}</span>
            <p class="text-xs text-muted-foreground leading-relaxed">
              {{ t('ui.configureDetailedRulesInModulesSensitiveInformationProtection') }}
            </p>
          </div>
        </div>
      </div>
    </form>

    <template #footer>
      <Button
        type="button"
        variant="outline"
        :disabled="loading"
        @click="handleCancel"
      >
        {{ t('common.cancel') }}
      </Button>
      <Button
        :disabled="loading || !form.name"
        @click="handleSubmit"
      >
        {{ submitLabel }}
      </Button>
    </template>
  </Dialog>
</template>

<script setup lang="ts">
import { ref, computed, watch } from 'vue'
import {
  Dialog,
  Button,
  Input,
  Label,
  Select,
  SelectTrigger,
  SelectValue,
  SelectContent,
  SelectItem,
  Switch,
} from '@/components/ui'
import { Server, SquarePen } from 'lucide-vue-next'
import HelpHint from '@/components/common/HelpHint.vue'
import { useToast } from '@/composables/useToast'
import { useConfirm } from '@/composables/useConfirm'
import { useFormDialog } from '@/composables/useFormDialog'
import { useI18n } from '@/i18n'
import {
  createProvider,
  normalizePoolAdvancedConfig,
  updateProvider,
  type CodexRequestCountryMode,
  type CodexRequestLocation,
  type ProviderType,
  type ProviderWithEndpointsSummary,
} from '@/api/endpoints'
import { parseApiError } from '@/utils/errorParser'
import { parseNumberInput } from '@/utils/form'
import {
  canConvertExistingProvider,
  formatProviderConversionConfirmation,
} from '@/features/providers/utils/providerConversion'

const props = defineProps<{
  modelValue: boolean
  provider?: ProviderWithEndpointsSummary | null  // 编辑模式时传入
  routingGroupId?: string
  routingGroupName?: string
  maxPriority?: number  // 当前已有的最大优先级值
  suggestedType?: ProviderType | null  // 推荐的目标类型（如官方域名检测提示）
}>()

const emit = defineEmits<{
  'update:modelValue': [value: boolean]
  'providerCreated': []
  'providerUpdated': [provider: ProviderWithEndpointsSummary]
}>()

const { t } = useI18n()

const { success, error: showError } = useToast()
const { confirm } = useConfirm()
const loading = ref(false)

// 内部状态
const internalOpen = computed(() => props.modelValue)

// 计算新建时的默认优先级
const defaultPriority = computed(() => {
  if (props.maxPriority != null) {
    return Math.min(props.maxPriority + 10, 10000)
  }
  return 100
})

const submitLabel = computed(() => {
  if (loading.value) {
    return isEditMode.value ? t('ui.saving') : t('ui.creating')
  }
  return isEditMode.value ? t('ui.save') : t('ui.create')
})

// 表单数据
const form = ref({
  name: '',
  provider_type: 'custom' as ProviderType,
  description: '',
  website: '',
  provider_priority: 100,
  // 状态配置
  is_active: true,
  rate_limit: undefined as number | undefined,
  concurrent_limit: undefined as number | undefined,
  // 请求配置
  max_retries: undefined as number | undefined,
  max_transfer_count: 0,
  max_transfer_timeout_seconds: 0,
  // 超时配置（秒）
  stream_first_byte_timeout: undefined as number | undefined,
  request_timeout: undefined as number | undefined,
  // 号池模式
  pool_mode_enabled: false,
  // Codex 专属配置
  codex_fingerprint_convergence_enabled: false,
  codex_anonymize_workspaces_enabled: false,
  codex_request_country_mode: 'passthrough' as CodexRequestCountryMode,
  codex_request_country: '',
  codex_align_location_fields_enabled: false,
  codex_location_country: '',
  codex_location_region: '',
  codex_location_city: '',
  codex_location_timezone: '',
  // Kiro 专属配置
  kiro_simulated_cache_enabled: false,
  // Responses WebSocket 配置
  responses_websocket_enabled: false,
})

const fixedProviderTypes = new Set<ProviderType>([
  'claude_code',
  'codex',
  'chatgpt_web',
  'kiro',
  'grok',
  'gemini_cli',
  'vertex_ai',
  'antigravity',
  'windsurf',
  'nous',
])

const providerTypeLabels: Readonly<Record<ProviderType, string>> = {
  custom: '自定义',
  claude_code: 'ClaudeCode',
  codex: 'Codex',
  chatgpt_web: 'ChatGPT Web',
  gemini_cli: 'Gemini CLI',
  antigravity: 'Antigravity',
  kiro: 'Kiro',
  grok: 'Grok',
  xai: 'xAI',
  nous: 'Nous',
  windsurf: 'Windsurf',
  vertex_ai: 'Vertex AI',
  deepseek: 'DeepSeek',
  openrouter: 'OpenRouter',
  moonshot: 'Moonshot',
  kimi_coding: 'Kimi Coding Plan',
  siliconflow: 'SiliconFlow',
  zhipu: '智谱 GLM',
  zai: 'Z.ai',
  minimax: 'MiniMax',
}

// 重置表单
function resetForm() {
  form.value = {
    name: '',
    provider_type: 'custom',
    description: '',
    website: '',
    provider_priority: defaultPriority.value,
    is_active: true,
    rate_limit: undefined,
    concurrent_limit: undefined,
    // 请求配置
    max_retries: undefined,
    max_transfer_count: 0,
    max_transfer_timeout_seconds: 0,
    // 超时配置
    stream_first_byte_timeout: undefined,
    request_timeout: undefined,
    // 号池模式
    pool_mode_enabled: false,
    // Codex 专属配置
    codex_fingerprint_convergence_enabled: false,
    codex_anonymize_workspaces_enabled: false,
    codex_request_country_mode: 'passthrough' as CodexRequestCountryMode,
    codex_request_country: '',
    codex_align_location_fields_enabled: false,
    codex_location_country: '',
    codex_location_region: '',
    codex_location_city: '',
    codex_location_timezone: '',
    // Kiro 专属配置
    kiro_simulated_cache_enabled: false,
    // Responses WebSocket 配置
    responses_websocket_enabled: false,
  }
}

// 加载提供商数据（编辑模式）
function loadProviderData() {
  if (!props.provider) return
  const poolAdvanced = normalizePoolAdvancedConfig(props.provider.pool_advanced)

  form.value = {
    name: props.provider.name,
    provider_type: (props.suggestedType && props.provider.provider_type === 'custom'
      ? props.suggestedType
      : props.provider.provider_type || 'custom') as ProviderType,
    description: props.provider.description || '',
    website: props.provider.website || '',
    provider_priority: props.provider.provider_priority || 999,
    is_active: props.provider.is_active,
    rate_limit: undefined,
    concurrent_limit: undefined,
    // 请求配置
    max_retries: props.provider.max_retries ?? undefined,
    max_transfer_count: props.provider.max_transfer_count ?? 0,
    max_transfer_timeout_seconds: props.provider.max_transfer_timeout_seconds ?? 0,
    // 超时配置
    stream_first_byte_timeout: props.provider.stream_first_byte_timeout ?? undefined,
    request_timeout: props.provider.request_timeout ?? undefined,
    // 号池模式
    pool_mode_enabled: poolAdvanced !== null,
    // Codex 专属配置
    codex_fingerprint_convergence_enabled: props.provider.codex_fingerprint_convergence_enabled ?? false,
    codex_anonymize_workspaces_enabled: props.provider.codex_anonymize_workspaces_enabled ?? false,
    codex_request_country_mode: props.provider.codex_request_country_mode ?? 'passthrough',
    codex_request_country: props.provider.codex_request_country ?? '',
    codex_align_location_fields_enabled: props.provider.codex_align_location_fields_enabled ?? false,
    codex_location_country: props.provider.codex_location?.country ?? '',
    codex_location_region: props.provider.codex_location?.region ?? '',
    codex_location_city: props.provider.codex_location?.city ?? '',
    codex_location_timezone: props.provider.codex_location?.timezone ?? '',
    // Kiro 专属配置
    kiro_simulated_cache_enabled: props.provider.kiro_simulated_cache_enabled ?? false,
    // Responses WebSocket 配置
    responses_websocket_enabled: props.provider.responses_websocket_enabled ?? false,
  }
}

// 使用 useFormDialog 统一处理对话框逻辑
const { isEditMode, handleDialogUpdate, handleCancel } = useFormDialog({
  isOpen: () => props.modelValue,
  entity: () => props.provider,
  isLoading: loading,
  onClose: () => emit('update:modelValue', false),
  loadData: loadProviderData,
  resetForm,
})

const canConvertProvider = computed(() => canConvertExistingProvider({
  providerType: props.provider?.provider_type,
  isEditMode: isEditMode.value,
}))

// 新建模式下切换 provider_type 时不自动开启号池模式
watch(() => form.value.provider_type, () => {
  if (!isEditMode.value) {
    form.value.pool_mode_enabled = false
  }
  if (form.value.provider_type !== 'kiro') {
    form.value.kiro_simulated_cache_enabled = false
  }
  if (form.value.provider_type !== 'codex') {
    form.value.codex_fingerprint_convergence_enabled = false
    form.value.codex_anonymize_workspaces_enabled = false
    form.value.codex_request_country_mode = 'passthrough'
    form.value.codex_request_country = ''
    form.value.codex_align_location_fields_enabled = false
    form.value.codex_location_country = ''
    form.value.codex_location_region = ''
    form.value.codex_location_city = ''
    form.value.codex_location_timezone = ''
  }
})

// 保存 Provider 请求配置；变更现有自定义 Provider 的类型前确认端点和 Key 的影响范围。
const handleSubmit = async () => {
  if (isEditMode.value && props.provider && form.value.provider_type !== props.provider.provider_type) {
    const confirmed = await confirm({
      title: t('providers.local.convertProviderType'),
      message: formatProviderConversionConfirmation({
        targetType: providerTypeLabels[form.value.provider_type],
        endpointCount: props.provider.total_endpoints,
        keyCount: props.provider.total_keys,
      }),
      confirmText: t('providers.local.confirmConversion'),
      variant: 'warning',
    })
    if (!confirmed) {
      form.value.provider_type = props.provider.provider_type || 'custom'
      return
    }
  }
  loading.value = true
  try {
    const currentPoolAdvanced = normalizePoolAdvancedConfig(props.provider?.pool_advanced)
    const basePayload = {
      name: form.value.name,
      provider_type: form.value.provider_type,
      description: form.value.description || undefined,
      website: form.value.website || undefined,
      responses_websocket_enabled: form.value.responses_websocket_enabled,
      is_active: form.value.is_active,
      // 请求配置
      max_retries: form.value.max_retries ?? undefined,
      max_transfer_count: form.value.max_transfer_count,
      max_transfer_timeout_seconds: form.value.max_transfer_timeout_seconds,
      // 超时配置（null 表示清除，使用全局配置）
      stream_first_byte_timeout: form.value.stream_first_byte_timeout ?? null,
      request_timeout: form.value.request_timeout ?? null,
      pool_advanced: form.value.pool_mode_enabled
        ? (currentPoolAdvanced ?? {})
        : null,
      ...(form.value.provider_type === 'codex'
        ? (() => {
            const locCountry = form.value.codex_location_country.trim().toUpperCase()
            const locRegion = form.value.codex_location_region.trim()
            const locCity = form.value.codex_location_city.trim()
            const locTimezone = form.value.codex_location_timezone.trim()
            const hasAnyLocationField = Boolean(locCountry || locRegion || locCity || locTimezone)
            const codexLocation: CodexRequestLocation | null = hasAnyLocationField
              ? {
                  country: locCountry,
                  region: locRegion,
                  city: locCity,
                  timezone: locTimezone,
                }
              : null
            const customCountry = form.value.codex_request_country.trim().toUpperCase()
            return {
              codex_fingerprint_convergence_enabled: form.value.codex_fingerprint_convergence_enabled,
              codex_anonymize_workspaces_enabled: form.value.codex_anonymize_workspaces_enabled,
              codex_request_country_mode: form.value.codex_request_country_mode,
              codex_request_country: form.value.codex_request_country_mode === 'custom' && customCountry
                ? customCountry
                : null,
              codex_align_location_fields_enabled: form.value.codex_align_location_fields_enabled,
              codex_location: codexLocation,
            }
          })()
        : {}),
      ...(form.value.provider_type === 'kiro'
        ? {
            config: {
              kiro: {
                simulated_cache_enabled: form.value.kiro_simulated_cache_enabled,
              },
            },
          }
        : {}),
    }

    if (isEditMode.value && props.provider) {
      // 更新提供商
      const updated = await updateProvider(props.provider.id, {
        ...basePayload,
        provider_priority: form.value.provider_priority,
      })
      success(t('ui.providerUpdated'))
      emit('providerUpdated', updated)
    } else {
      // 创建提供商（优先级由后端自动置顶）
      await createProvider({ ...basePayload, routing_group_id: props.routingGroupId })
      success(t('ui.providerCreatedYouCanAddEndpointsAndKeysAndAdjust'), t('ui.createdSuccessfully'))
      emit('providerCreated')
    }

    emit('update:modelValue', false)
  } catch (error: unknown) {
    const action = isEditMode.value ? t('ui.update') : t('ui.create')
    showError(parseApiError(error, t('ui.failedToValueProvider', { value: action })), t('ui.failedToValue', { value: action }))
  } finally {
    loading.value = false
  }
}
</script>
