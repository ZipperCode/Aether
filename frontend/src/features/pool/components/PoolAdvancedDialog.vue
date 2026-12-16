<template>
  <Dialog
    :model-value="modelValue"
    :title="t('ui.advancedSettings')"
    :description="t('ui.cooldownsWarmPoolAndOtherAdvancedSettings')"
    size="3xl"
    @update:model-value="emit('update:modelValue', $event)"
  >
    <div class="max-h-[calc(100dvh-13rem)] space-y-5 overflow-y-auto overscroll-contain pr-1 sm:max-h-[min(72vh,42rem)] sm:space-y-6 sm:pr-2">
      <section
        v-if="isAntigravity"
        class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5"
      >
        <div class="space-y-1">
          <h3 class="text-sm font-semibold">
            {{ t('providers.local.antigravityProtection') }}
          </h3>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('providers.local.antigravityProtectionHint') }}
          </p>
        </div>
        <div class="space-y-2">
          <div class="flex items-center justify-between gap-3">
            <Label for="antigravity-tos-pause">{{ t('providers.local.antigravityTosPause') }}</Label>
            <Switch
              id="antigravity-tos-pause"
              v-model="antigravityForm.tos_pause_enabled"
            />
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('providers.local.antigravityTosPauseHint') }}
          </p>
          <div
            v-if="antigravityForm.tos_pause_enabled"
            class="space-y-1.5"
          >
            <Label for="antigravity-pause-seconds">{{ t('providers.local.antigravityPauseSeconds') }}</Label>
            <Input
              id="antigravity-pause-seconds"
              v-model="antigravityForm.tos_pause_seconds"
              type="number"
              min="1"
              max="86400"
            />
          </div>
        </div>
        <div class="space-y-2">
          <div class="flex items-center justify-between gap-3">
            <Label for="antigravity-short-retry">{{ t('providers.local.antigravityShortRetry') }}</Label>
            <Switch
              id="antigravity-short-retry"
              v-model="antigravityForm.short_retry_enabled"
            />
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('providers.local.antigravityShortRetryHint') }}
          </p>
          <div
            v-if="antigravityForm.short_retry_enabled"
            class="space-y-1.5"
          >
            <Label for="antigravity-retry-ms">{{ t('providers.local.antigravityRetryDelayMs') }}</Label>
            <Input
              id="antigravity-retry-ms"
              v-model="antigravityForm.short_retry_max_delay_ms"
              type="number"
              min="1"
              max="7000"
            />
          </div>
        </div>
        <div class="space-y-3">
          <div class="flex items-center justify-between gap-3">
            <Label for="antigravity-neutralization">{{ t('providers.local.antigravityNeutralization') }}</Label>
            <Switch
              id="antigravity-neutralization"
              v-model="antigravityForm.identity_neutralization_enabled"
            />
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('providers.local.antigravityNeutralizationHint') }}
          </p>
          <template v-if="antigravityForm.identity_neutralization_enabled">
            <div class="space-y-1.5">
              <Label for="antigravity-neutralization-mode">{{ t('providers.local.antigravityNeutralizationMode') }}</Label>
              <select
                id="antigravity-neutralization-mode"
                v-model="antigravityForm.identity_neutralization_mode"
                class="flex w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
              >
                <option value="exact">{{ t('providers.local.antigravityNeutralizationExact') }}</option>
                <option value="literal">{{ t('providers.local.antigravityNeutralizationLiteral') }}</option>
                <option value="opening_identity">{{ t('providers.local.antigravityNeutralizationOpening') }}</option>
              </select>
              <p
                v-if="antigravityForm.identity_neutralization_mode === 'opening_identity'"
                class="text-xs leading-5 text-muted-foreground"
              >
                {{ t('providers.local.antigravityNeutralizationOpeningHint') }}
              </p>
              <p
                v-if="antigravityForm.identity_neutralization_mode === 'literal'"
                class="text-xs leading-5 text-muted-foreground"
              >
                {{ t('providers.local.antigravityNeutralizationLiteralHint') }}
              </p>
            </div>
            <template v-if="antigravityForm.identity_neutralization_mode !== 'opening_identity'">
              <div
                v-for="(rule, index) in antigravityForm.identity_neutralization_rules"
                :key="index"
                class="space-y-2 rounded-xl border border-border/60 p-3"
              >
                <Label :for="`antigravity-rule-match-${index}`">{{ t(antigravityForm.identity_neutralization_mode === 'literal' ? 'providers.local.antigravityLiteralMatch' : 'providers.local.antigravityRuleMatch') }}</Label>
                <textarea
                  :id="`antigravity-rule-match-${index}`"
                  v-model="rule.match"
                  rows="3"
                  class="flex w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
                />
                <Label :for="`antigravity-rule-replacement-${index}`">{{ t('providers.local.antigravityRuleReplacement') }}</Label>
                <textarea
                  :id="`antigravity-rule-replacement-${index}`"
                  v-model="rule.replacement"
                  rows="3"
                  class="flex w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
                />
                <Button
                  variant="outline"
                  @click="antigravityForm.identity_neutralization_rules.splice(index, 1)"
                >
                  {{ t('providers.local.antigravityRemoveRule') }}
                </Button>
              </div>
              <Button
                variant="outline"
                :disabled="antigravityForm.identity_neutralization_rules.length >= 32"
                @click="antigravityForm.identity_neutralization_rules.push({ match: '', replacement: '' })"
              >
                {{ t('providers.local.antigravityAddRule') }}
              </Button>
            </template>
          </template>
        </div>
      </section>
      <section class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5">
        <div class="space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">
              {{ t('ui.cooldownsAndWarmPool') }}
            </h3>
            <span class="rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"> {{ t('ui.corePolicies') }} </span>
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('ui.configureCooldownsAdaptiveWarmPoolsAndInvalidAccountCleanup') }}
          </p>
        </div>

        <div class="grid gap-3 lg:grid-cols-2">
          <div
            v-for="item in healthToggleCards"
            :key="item.key"
            class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-start sm:justify-between lg:items-center"
          >
            <div class="min-w-0 flex-1 space-y-1">
              <div class="flex items-center gap-1.5">
                <span class="text-sm font-medium">{{ item.label }}</span>
                <TooltipProvider
                  :delay-duration="100"
                >
                  <Tooltip>
                    <TooltipTrigger as-child>
                      <button
                        type="button"
                        :title="item.description"
                        :aria-label="t('ui.valueHelpa3a0066', { value: item.label })"
                        class="hidden lg:inline-flex items-center justify-center rounded-sm p-0.5 text-muted-foreground transition-colors hover:bg-muted/60 hover:text-foreground"
                      >
                        <CircleHelp class="h-3.5 w-3.5" />
                      </button>
                    </TooltipTrigger>
                    <TooltipContent
                      side="top"
                      :side-offset="8"
                      class="max-w-xs px-3 py-2 text-xs leading-5"
                    >
                      {{ item.description }}
                    </TooltipContent>
                  </Tooltip>
                </TooltipProvider>
              </div>
              <p class="text-xs leading-5 text-muted-foreground lg:hidden">
                {{ item.description }}
              </p>
            </div>
            <Switch
              :model-value="getHealthToggleValue(item.key)"
              class="shrink-0"
              @update:model-value="(v: boolean) => updateHealthToggleValue(item.key, v)"
            />
          </div>
        </div>

        <div
          v-if="form.account_self_check_enabled"
          class="space-y-3 rounded-xl border border-dashed border-primary/25 bg-primary/5 p-4"
        >
          <div class="grid gap-3 sm:grid-cols-2">
            <div class="space-y-1.5">
              <Label> {{ t('ui.selfCheckInterval') }} <span class="text-xs text-muted-foreground">{{ t('ui.minutes') }}</span>
              </Label>
              <Input
                :model-value="form.account_self_check_interval_minutes ?? ''"
                type="number"
                min="1"
                max="1440"
                placeholder="60"
                @update:model-value="(v) => form.account_self_check_interval_minutes = parseNum(v)"
              />
            </div>
            <div class="space-y-1.5">
              <Label> {{ t('ui.selfCheckConcurrency') }} </Label>
              <Input
                :model-value="form.account_self_check_concurrency ?? ''"
                type="number"
                min="1"
                max="64"
                placeholder="4"
                @update:model-value="(v) => form.account_self_check_concurrency = parseNum(v)"
              />
            </div>
          </div>
        </div>

        <div
          class="grid gap-3 sm:grid-cols-2"
          :class="cooldownFieldLayout.desktopColumnsClass"
        >
          <div class="space-y-1.5">
            <Label> {{ t('ui.429Cooldown') }} <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              :model-value="form.rate_limit_cooldown_seconds ?? ''"
              type="number"
              min="10"
              max="3600"
              placeholder="300"
              @update:model-value="(v) => form.rate_limit_cooldown_seconds = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label> {{ t('ui.529Cooldown') }} <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              :model-value="form.overload_cooldown_seconds ?? ''"
              type="number"
              min="5"
              max="600"
              placeholder="30"
              @update:model-value="(v) => form.overload_cooldown_seconds = parseNum(v)"
            />
          </div>
        </div>
      </section>
      <section class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5">
        <div class="space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">
              {{ t('pool.advanced.modelDiscoveryTitle') }}
            </h3>
            <span class="rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground">
              {{ t('pool.advanced.optInBadge') }}
            </span>
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('pool.advanced.modelDiscoveryDesc') }}
          </p>
        </div>

        <div class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-center sm:justify-between">
          <div class="min-w-0 flex-1 space-y-1">
            <Label
              for="pool-auto-publish-discovered-models"
              class="text-sm font-medium"
            >
              {{ t('pool.advanced.autoPublishDiscoveredModels') }}
            </Label>
            <p class="text-xs leading-5 text-muted-foreground">
              {{ t('pool.advanced.autoPublishDiscoveredModelsDesc') }}
            </p>
          </div>
          <Switch
            id="pool-auto-publish-discovered-models"
            v-model="form.auto_publish_discovered_models"
            data-testid="pool-auto-publish-discovered-models"
            class="shrink-0"
          />
        </div>
      </section>

      <section class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5">
        <div class="space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">
              {{ t('ui.batchActions') }}
            </h3>
            <span class="rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"> {{ t('ui.taskThroughput') }} </span>
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('ui.controlParallelRequestsForOauthRefreshAdaptiveWarmPoolsAnd') }}
          </p>
        </div>

        <div class="grid gap-3 rounded-xl bg-muted/30 p-4 sm:grid-cols-2 xl:grid-cols-4">
          <div class="space-y-1.5">
            <Label> {{ t('ui.concurrency') }} </Label>
            <Input
              :model-value="form.batch_concurrency ?? ''"
              type="number"
              min="1"
              max="32"
              placeholder="8"
              @update:model-value="(v) => form.batch_concurrency = parseNum(v)"
            />
            <p class="text-[11px] leading-5 text-muted-foreground">
              {{ t('ui.leaveEmptyToUseDefaultsHigherValuesSpeedUpBulk') }}
            </p>
          </div>
          <div class="space-y-1.5">
            <Label> {{ t('ui.probeConcurrency') }} </Label>
            <Input
              :model-value="form.probe_concurrency ?? ''"
              type="number"
              min="1"
              max="64"
              placeholder="4"
              @update:model-value="(v) => form.probe_concurrency = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label> {{ t('ui.scoringTopN') }} </Label>
            <Input
              :model-value="form.score_top_n ?? ''"
              type="number"
              min="1"
              max="4096"
              placeholder="128"
              @update:model-value="(v) => form.score_top_n = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label> {{ t('ui.fallbackScan') }} </Label>
            <Input
              :model-value="form.score_fallback_scan_limit ?? ''"
              type="number"
              min="1"
              max="100000"
              placeholder="1024"
              @update:model-value="(v) => form.score_fallback_scan_limit = parseNum(v)"
            />
          </div>
        </div>
      </section>

      <section class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5">
        <div class="space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">
              {{ t('ui.scoringRules') }}
            </h3>
            <span class="rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"> {{ t('ui.candidateOrdering') }} </span>
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('ui.adjustTheWeightsOfProbeResultsHealthQuotaLatencyAnd') }}
          </p>
        </div>

        <div class="grid gap-3 lg:grid-cols-3">
          <div class="space-y-1.5">
            <Label>{{ t('ui.priorityWeight') }}</Label>
            <Input
              :model-value="form.score_weight_manual_priority ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.30"
              @update:model-value="(v) => form.score_weight_manual_priority = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.healthWeight') }}</Label>
            <Input
              :model-value="form.score_weight_health ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.20"
              @update:model-value="(v) => form.score_weight_health = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.probeFreshnessWeight') }}</Label>
            <Input
              :model-value="form.score_weight_probe_freshness ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.15"
              @update:model-value="(v) => form.score_weight_probe_freshness = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.remainingQuotaWeight') }}</Label>
            <Input
              :model-value="form.score_weight_quota_remaining ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.15"
              @update:model-value="(v) => form.score_weight_quota_remaining = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.latencyWeight') }}</Label>
            <Input
              :model-value="form.score_weight_latency ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.10"
              @update:model-value="(v) => form.score_weight_latency = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.costLruWeight') }}</Label>
            <Input
              :model-value="form.score_weight_cost_lru ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.10"
              @update:model-value="(v) => form.score_weight_cost_lru = parseNum(v)"
            />
          </div>
        </div>

        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          <div class="space-y-1.5">
            <Label> {{ t('ui.probeFreshnessTtl') }} <span class="text-xs text-muted-foreground">{{ t('ui.seconds') }}</span>
            </Label>
            <Input
              :model-value="form.probe_freshness_ttl_seconds ?? ''"
              type="number"
              min="1"
              max="604800"
              placeholder="1800"
              @update:model-value="(v) => form.probe_freshness_ttl_seconds = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.probeFailurePenalty') }}</Label>
            <Input
              :model-value="form.probe_failure_penalty ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.05"
              @update:model-value="(v) => form.probe_failure_penalty = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.requestFailurePenalty') }}</Label>
            <Input
              :model-value="form.request_failure_penalty ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.001"
              placeholder="0.005"
              @update:model-value="(v) => form.request_failure_penalty = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.probeFailureCooldownThreshold') }}</Label>
            <Input
              :model-value="form.probe_failure_cooldown_threshold ?? ''"
              type="number"
              min="0"
              max="100"
              placeholder="3"
              @update:model-value="(v) => form.probe_failure_cooldown_threshold = parseNum(v)"
            />
          </div>
          <div class="space-y-1.5">
            <Label>{{ t('ui.unschedulableScoreCeiling') }}</Label>
            <Input
              :model-value="form.unschedulable_score_cap ?? ''"
              type="number"
              min="0"
              max="1"
              step="0.01"
              placeholder="0.05"
              @update:model-value="(v) => form.unschedulable_score_cap = parseNum(v)"
            />
          </div>
        </div>
      </section>

      <section
        v-if="isClaudeCode"
        class="space-y-4 rounded-2xl border border-border/60 bg-card/70 p-4 sm:p-5"
      >
        <div class="space-y-1">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">
              Claude Code
            </h3>
            <span class="rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"> {{ t('ui.requestConstraints') }} </span>
          </div>
          <p class="text-xs leading-5 text-muted-foreground">
            {{ t('ui.manageCliRequestRestrictionsSessionsAndMetadataOrCacheCompatibility') }}
          </p>
        </div>

        <div class="grid gap-3 lg:grid-cols-2">
          <div class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="space-y-1">
              <span class="text-sm font-medium">{{ t('ui.sessionIdMasking') }}</span>
              <p class="text-xs leading-5 text-muted-foreground">
                {{ t('ui.useAFixedSessionSegmentInMetadataUserId') }}
              </p>
            </div>
            <Switch
              :model-value="claudeForm.session_id_masking_enabled"
              class="shrink-0"
              @update:model-value="(v: boolean) => claudeForm.session_id_masking_enabled = v"
            />
          </div>

          <div class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="space-y-1">
              <span class="text-sm font-medium">{{ t('ui.cliClientsOnly') }}</span>
              <p class="text-xs leading-5 text-muted-foreground">
                {{ t('ui.allowOnlyClaudeCodeCliRequestFormats') }}
              </p>
            </div>
            <Switch
              :model-value="claudeForm.cli_only_enabled"
              class="shrink-0"
              @update:model-value="(v: boolean) => claudeForm.cli_only_enabled = v"
            />
          </div>

          <div class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="space-y-1">
              <span class="text-sm font-medium">{{ t('ui.unifiedCacheTtl') }}</span>
              <p class="text-xs leading-5 text-muted-foreground">
                {{ t('ui.requireAllCacheControlValuesToUseTheSameTtl') }}
              </p>
            </div>
            <Switch
              :model-value="claudeForm.cache_ttl_override_enabled"
              class="shrink-0"
              @update:model-value="(v: boolean) => claudeForm.cache_ttl_override_enabled = v"
            />
          </div>

          <div class="flex flex-col gap-3 rounded-xl border border-border/60 bg-muted/30 p-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="space-y-1">
              <span class="text-sm font-medium">{{ t('ui.sessionCountLimit') }}</span>
              <p class="text-xs leading-5 text-muted-foreground">
                {{ t('ui.limitActiveSessionsPerKeyToReduceProlongedResourceUse') }}
              </p>
            </div>
            <Switch
              :model-value="claudeForm.session_control_enabled"
              class="shrink-0"
              @update:model-value="(v: boolean) => claudeForm.session_control_enabled = v"
            />
          </div>
        </div>

        <div
          v-if="claudeForm.cache_ttl_override_enabled"
          class="rounded-xl border border-dashed border-primary/25 bg-primary/5 p-4"
        >
          <div class="space-y-1.5">
            <Label>{{ t('ui.ttlType') }}</Label>
            <div class="flex w-fit gap-0.5 rounded-md bg-muted/40 p-0.5">
              <button
                v-for="opt in ['ephemeral']"
                :key="opt"
                type="button"
                class="rounded px-2.5 py-1 text-xs font-medium transition-all"
                :class="[
                  claudeForm.cache_ttl_override_target === opt
                    ? 'bg-primary text-primary-foreground shadow-sm'
                    : 'text-muted-foreground hover:bg-background/50 hover:text-foreground'
                ]"
                @click="claudeForm.cache_ttl_override_target = opt"
              >
                {{ opt }}
              </button>
            </div>
          </div>
        </div>

        <div
          v-if="claudeForm.session_control_enabled"
          class="rounded-xl border border-dashed border-primary/25 bg-primary/5 p-4"
        >
          <div class="grid gap-3 sm:grid-cols-2">
            <div class="space-y-1.5">
              <Label> {{ t('ui.maximumSessions') }} </Label>
              <Input
                :model-value="claudeForm.max_sessions ?? ''"
                type="number"
                min="1"
                max="100"
                :placeholder="t('ui.emptyUnlimited')"
                @update:model-value="(v) => claudeForm.max_sessions = parseNum(v)"
              />
            </div>
            <div class="space-y-1.5">
              <Label> {{ t('ui.idleTimeout') }} <span class="text-xs text-muted-foreground">{{ t('ui.minutes') }}</span>
              </Label>
              <Input
                :model-value="claudeForm.session_idle_timeout_minutes ?? ''"
                type="number"
                min="1"
                max="1440"
                placeholder="5"
                @update:model-value="(v) => claudeForm.session_idle_timeout_minutes = parseNum(v) ?? 5"
              />
            </div>
          </div>
        </div>
      </section>

      <!-- 值班排班与日耗上限 -->
      <section class="space-y-4 rounded-xl border border-border/70 bg-background/80 p-4">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
          <div class="space-y-1">
            <h4 class="text-sm font-semibold">
              {{ t('ui.poolDutySchedule') }}
            </h4>
            <p class="text-xs leading-5 text-muted-foreground">
              {{ t('ui.poolDutyScheduleDesc') }}
            </p>
          </div>
          <Switch
            id="pool-duty-schedule-enabled"
            :model-value="dutyForm.enabled"
            class="shrink-0"
            @update:model-value="(v: boolean) => dutyForm.enabled = v"
          />
        </div>

        <div
          v-if="dutyForm.enabled"
          class="space-y-4 rounded-xl border border-dashed border-primary/25 bg-primary/5 p-4"
        >
          <div class="grid gap-3 sm:grid-cols-3">
            <div class="space-y-1.5">
              <Label for="pool-duty-timezone">{{ t('ui.poolDutyTimezone') }}</Label>
              <Input
                id="pool-duty-timezone"
                :model-value="dutyForm.timezone"
                placeholder="Asia/Shanghai"
                @update:model-value="(v) => dutyForm.timezone = String(v)"
              />
            </div>
            <div class="space-y-1.5">
              <Label for="pool-duty-off-shift-behavior">{{ t('ui.poolDutyOffShiftBehavior') }}</Label>
              <select
                id="pool-duty-off-shift-behavior"
                v-model="dutyForm.off_shift_behavior"
                class="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm shadow-sm focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <option value="hard_exclude">{{ t('ui.poolDutyOffShiftHardExclude') }}</option>
                <option value="soft_penalty">{{ t('ui.poolDutyOffShiftSoftPenalty') }}</option>
              </select>
            </div>
            <div class="space-y-1.5">
              <Label for="pool-duty-daily-limit">{{ t('ui.poolDutyDailyUsageLimitPercent') }}</Label>
              <Input
                id="pool-duty-daily-limit"
                :model-value="dutyForm.daily_usage_limit_percent ?? ''"
                type="number"
                min="1"
                max="100"
                :placeholder="t('ui.emptyUnlimited')"
                @update:model-value="(v) => dutyForm.daily_usage_limit_percent = parseNum(v) ?? null"
              />
            </div>
          </div>

          <div class="space-y-2">
            <div class="flex items-center justify-between">
              <Label>{{ t('ui.poolDutyShifts') }}</Label>
              <Button
                type="button"
                variant="outline"
                size="sm"
                @click="addDutyShift"
              >
                {{ t('ui.poolDutyAddShift') }}
              </Button>
            </div>
            <div
              v-for="(shift, idx) in dutyForm.shifts"
              :key="shift.id || idx"
              class="grid items-end gap-2 sm:grid-cols-[1fr_1fr_auto]"
            >
              <div class="space-y-1">
                <Label :for="`pool-duty-shift-start-${idx}`" class="text-xs text-muted-foreground">{{ t('ui.poolDutyShiftStart') }}</Label>
                <Input
                  :id="`pool-duty-shift-start-${idx}`"
                  :model-value="shift.start"
                  type="time"
                  @update:model-value="(v) => shift.start = String(v)"
                />
              </div>
              <div class="space-y-1">
                <Label :for="`pool-duty-shift-end-${idx}`" class="text-xs text-muted-foreground">{{ t('ui.poolDutyShiftEnd') }}</Label>
                <Input
                  :id="`pool-duty-shift-end-${idx}`"
                  :model-value="shift.end"
                  type="time"
                  @update:model-value="(v) => shift.end = String(v)"
                />
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                @click="removeDutyShift(idx)"
              >
                {{ t('ui.poolDutyRemoveShift') }}
              </Button>
            </div>
          </div>
        </div>
      </section>

      <!-- 异常自动冻结与探活恢复 -->
      <section class="space-y-4 rounded-xl border border-border/70 bg-background/80 p-4">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
          <div class="space-y-1">
            <h4 class="text-sm font-semibold">
              {{ t('ui.poolErrorProtection') }}
            </h4>
            <p class="text-xs leading-5 text-muted-foreground">
              {{ t('ui.poolErrorProtectionDesc') }}
            </p>
          </div>
          <Switch
            id="pool-error-protection-enabled"
            :model-value="errorProtectionForm.enabled"
            class="shrink-0"
            @update:model-value="(v: boolean) => errorProtectionForm.enabled = v"
          />
        </div>

        <div
          v-if="errorProtectionForm.enabled"
          class="space-y-3 rounded-xl border border-dashed border-primary/25 bg-primary/5 p-4"
        >
          <div class="flex justify-end">
            <Button
              type="button"
              variant="outline"
              size="sm"
              @click="addErrorProtectionRule"
            >
              {{ t('ui.poolErrorProtectionAddRule') }}
            </Button>
          </div>

          <div
            v-for="(rule, idx) in errorProtectionForm.rules"
            :key="rule.id || idx"
            class="space-y-3 rounded-lg border border-border/60 bg-background/80 p-3"
          >
            <div class="grid gap-3 sm:grid-cols-3">
              <div class="space-y-1">
                <Label :for="`pool-ep-name-${idx}`">{{ t('ui.poolErrorProtectionRuleName') }}</Label>
                <Input
                  :id="`pool-ep-name-${idx}`"
                  :model-value="rule.name"
                  placeholder="Risk 403"
                  @update:model-value="(v) => rule.name = String(v)"
                />
              </div>
              <div class="space-y-1">
                <Label :for="`pool-ep-status-${idx}`">{{ t('ui.poolErrorProtectionStatusCodes') }}</Label>
                <Input
                  :id="`pool-ep-status-${idx}`"
                  :model-value="rule.status_codes_text"
                  placeholder="403, 429"
                  @update:model-value="(v) => rule.status_codes_text = String(v)"
                />
              </div>
              <div class="space-y-1">
                <Label :for="`pool-ep-cooldown-${idx}`">{{ t('ui.poolErrorProtectionCooldownSeconds') }}</Label>
                <Input
                  :id="`pool-ep-cooldown-${idx}`"
                  :model-value="rule.cooldown_seconds"
                  type="number"
                  min="30"
                  max="86400"
                  @update:model-value="(v) => rule.cooldown_seconds = parseNum(v) ?? 600"
                />
              </div>
            </div>

            <div class="grid gap-3 sm:grid-cols-2">
              <div class="space-y-1">
                <Label :for="`pool-ep-codes-${idx}`">{{ t('ui.poolErrorProtectionErrorCodes') }}</Label>
                <Input
                  :id="`pool-ep-codes-${idx}`"
                  :model-value="rule.error_codes_text"
                  placeholder="account_suspended, risk_blocked"
                  @update:model-value="(v) => rule.error_codes_text = String(v)"
                />
              </div>
              <div class="space-y-1">
                <Label :for="`pool-ep-messages-${idx}`">{{ t('ui.poolErrorProtectionMessagePatterns') }}</Label>
                <Input
                  :id="`pool-ep-messages-${idx}`"
                  :model-value="rule.message_patterns_text"
                  placeholder="temporarily restricted"
                  @update:model-value="(v) => rule.message_patterns_text = String(v)"
                />
              </div>
            </div>

            <div class="flex items-center justify-between gap-2">
              <label class="flex items-center gap-2 text-xs text-muted-foreground">
                <Switch
                  :id="`pool-ep-probe-${idx}`"
                  :model-value="rule.auto_probe_recovery"
                  @update:model-value="(v: boolean) => rule.auto_probe_recovery = v"
                />
                <span>{{ t('ui.poolErrorProtectionAutoProbe') }}</span>
              </label>
              <Button
                type="button"
                variant="outline"
                size="sm"
                @click="removeErrorProtectionRule(idx)"
              >
                {{ t('ui.poolErrorProtectionRemoveRule') }}
              </Button>
            </div>
          </div>
        </div>
      </section>
    </div>

    <template #footer>
      <Button
        variant="outline"
        class="min-w-[96px] flex-1 sm:flex-none"
        :disabled="loading"
        @click="emit('update:modelValue', false)"
      >
        {{ t('common.cancel') }}
      </Button>
      <Button
        class="min-w-[96px] flex-1 sm:flex-none"
        :disabled="loading"
        @click="handleSave"
      >
        {{ loading ? t('ui.saving') : t('ui.save') }}
      </Button>
    </template>
  </Dialog>
</template>

<script setup lang="ts">
import { useI18n } from '@/i18n'

import { computed, ref, watch } from 'vue'
import { CircleHelp } from 'lucide-vue-next'
import { Dialog, Button, Input, Label, Switch, Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from '@/components/ui'
import { useToast } from '@/composables/useToast'
import { parseApiError } from '@/utils/errorParser'
import { getProvider, updateProvider } from '@/api/endpoints'
import { mergePoolAdvancedPatch } from '@/features/pool/utils/poolSchedulingDialog'
import {
  buildPoolCooldownFieldLayout,
  buildPoolHealthToggleCards,
  type PoolHealthToggleKey,
} from '@/features/pool/utils/poolAdvancedDialog'
import type {
  PoolAdvancedConfig,
  PoolOffShiftBehavior,
  ClaudeCodeAdvancedConfig,
  ProviderWithEndpointsSummary,
} from '@/api/endpoints/types/provider'

const props = defineProps<{
  modelValue: boolean
  providerId: string
  providerType?: string
  currentConfig: PoolAdvancedConfig | null
  currentClaudeConfig?: ClaudeCodeAdvancedConfig | null
}>()

const emit = defineEmits<{
  'update:modelValue': [value: boolean]
  saved: [provider: ProviderWithEndpointsSummary]
}>()

const { t } = useI18n()

const { success, error: showError } = useToast()
const loading = ref(false)
let dialogRevision = 0

const isClaudeCode = computed(() => {
  return (props.providerType || '').trim().toLowerCase() === 'claude_code'
})

const isAntigravity = computed(() => (props.providerType || '').trim().toLowerCase() === 'antigravity')
const antigravityForm = ref({
  tos_pause_enabled: false,
  tos_pause_seconds: 900 as number | string,
  short_retry_enabled: false,
  short_retry_max_delay_ms: 2000 as number | string,
  identity_neutralization_enabled: false,
  identity_neutralization_mode: 'exact' as 'exact' | 'literal' | 'opening_identity',
  identity_neutralization_rules: [] as Array<{ match: string, replacement: string }>,
})

const healthToggleCards = buildPoolHealthToggleCards()
const cooldownFieldLayout = buildPoolCooldownFieldLayout()

const form = ref({
  rate_limit_cooldown_seconds: null as number | null | undefined,
  overload_cooldown_seconds: null as number | null | undefined,
  batch_concurrency: null as number | null | undefined,
  probe_concurrency: null as number | null | undefined,
  score_top_n: null as number | null | undefined,
  score_fallback_scan_limit: null as number | null | undefined,
  score_weight_manual_priority: null as number | null | undefined,
  score_weight_health: null as number | null | undefined,
  score_weight_probe_freshness: null as number | null | undefined,
  score_weight_quota_remaining: null as number | null | undefined,
  score_weight_latency: null as number | null | undefined,
  score_weight_cost_lru: null as number | null | undefined,
  probe_freshness_ttl_seconds: null as number | null | undefined,
  unschedulable_score_cap: null as number | null | undefined,
  probe_failure_penalty: null as number | null | undefined,
  request_failure_penalty: null as number | null | undefined,
  probe_failure_cooldown_threshold: null as number | null | undefined,
  probing_enabled: false,
  account_self_check_enabled: false,
  account_self_check_interval_minutes: null as number | null | undefined,
  account_self_check_concurrency: null as number | null | undefined,
  auto_remove_banned_keys: false,
  auto_remove_quota_exhausted_keys: false,
  ignore_exhausted_accounts: false,
  auto_publish_discovered_models: false,
})

interface ClaudeFormState {
  session_control_enabled: boolean
  max_sessions: number | undefined
  session_idle_timeout_minutes: number
  session_id_masking_enabled: boolean
  cache_ttl_override_enabled: boolean
  cache_ttl_override_target: string
  cli_only_enabled: boolean
}

const claudeForm = ref<ClaudeFormState>({
  session_control_enabled: true,
  max_sessions: undefined,
  session_idle_timeout_minutes: 5,
  session_id_masking_enabled: true,
  cache_ttl_override_enabled: false,
  cache_ttl_override_target: 'ephemeral',
  cli_only_enabled: false,
})

interface DutyShiftFormItem {
  id: string
  start: string
  end: string
}

const dutyForm = ref({
  enabled: false,
  timezone: 'Asia/Shanghai',
  off_shift_behavior: 'hard_exclude' as PoolOffShiftBehavior,
  daily_usage_limit_percent: null as number | null,
  shifts: [] as DutyShiftFormItem[],
})

interface ErrorProtectionRuleFormItem {
  id: string
  name: string
  enabled: boolean
  status_codes_text: string
  error_codes_text: string
  message_patterns_text: string
  cooldown_seconds: number
  auto_probe_recovery: boolean
}

const errorProtectionForm = ref({
  enabled: false,
  rules: [] as ErrorProtectionRuleFormItem[],
})

function formatMinutesToHHMM(totalMinutes: number): string {
  const clamped = Math.max(0, Math.min(1439, Math.floor(totalMinutes)))
  const hh = String(Math.floor(clamped / 60)).padStart(2, '0')
  const mm = String(clamped % 60).padStart(2, '0')
  return `${hh}:${mm}`
}

function parseHHMMToMinutes(value: string): number {
  const [hRaw, mRaw] = value.split(':')
  const h = Number(hRaw)
  const m = Number(mRaw)
  if (!Number.isFinite(h) || !Number.isFinite(m)) return 0
  return Math.max(0, Math.min(1439, Math.floor(h) * 60 + Math.floor(m)))
}

function splitCommaPatterns(text: string): string[] {
  return text.split(',').map(item => item.trim()).filter(Boolean)
}

function parseStatusCodes(text: string): number[] {
  return splitCommaPatterns(text)
    .map(token => Number(token))
    .filter(code => Number.isInteger(code) && code >= 400 && code <= 599)
}

function addDutyShift(): void {
  dutyForm.value.shifts.push({
    id: `shift-${dutyForm.value.shifts.length + 1}`,
    start: '09:00',
    end: '22:00',
  })
}

function removeDutyShift(index: number): void {
  dutyForm.value.shifts.splice(index, 1)
}

function addErrorProtectionRule(): void {
  errorProtectionForm.value.rules.push({
    id: `rule-${errorProtectionForm.value.rules.length + 1}`,
    name: '',
    enabled: true,
    status_codes_text: '403, 429',
    error_codes_text: '',
    message_patterns_text: '',
    cooldown_seconds: 600,
    auto_probe_recovery: true,
  })
}

function removeErrorProtectionRule(index: number): void {
  errorProtectionForm.value.rules.splice(index, 1)
}

function parseNum(v: string | number): number | undefined {
  if (v === '' || v === null || v === undefined) return undefined
  const n = Number(v)
  return Number.isNaN(n) ? undefined : n
}

function getHealthToggleValue(key: PoolHealthToggleKey): boolean {
  switch (key) {
    case 'probing_enabled':
      return form.value.probing_enabled
    case 'account_self_check_enabled':
      return form.value.account_self_check_enabled
    case 'auto_remove_banned_keys':
      return form.value.auto_remove_banned_keys
    case 'auto_remove_quota_exhausted_keys':
      return form.value.auto_remove_quota_exhausted_keys
    case 'ignore_exhausted_accounts':
      return form.value.ignore_exhausted_accounts
  }
}

function updateHealthToggleValue(key: PoolHealthToggleKey, value: boolean): void {
  switch (key) {
    case 'probing_enabled':
      form.value.probing_enabled = value
      return
    case 'account_self_check_enabled':
      form.value.account_self_check_enabled = value
      return
    case 'auto_remove_banned_keys':
      form.value.auto_remove_banned_keys = value
      return
    case 'auto_remove_quota_exhausted_keys':
      form.value.auto_remove_quota_exhausted_keys = value
      return
    case 'ignore_exhausted_accounts':
      form.value.ignore_exhausted_accounts = value
  }
}

watch([() => props.modelValue, () => props.providerId], ([open]) => {
  dialogRevision += 1
  loading.value = false
  if (!open) return

  const cfg = props.currentConfig
  const scoreRules = cfg?.score_rules
  const scoreWeights = scoreRules?.weights
  const antigravity = cfg?.antigravity
  antigravityForm.value = {
    tos_pause_enabled: antigravity?.tos_pause_enabled ?? false,
    tos_pause_seconds: antigravity?.tos_pause_seconds ?? 900,
    short_retry_enabled: antigravity?.short_retry_enabled ?? false,
    short_retry_max_delay_ms: antigravity?.short_retry_max_delay_ms ?? 2000,
    identity_neutralization_enabled: antigravity?.identity_neutralization_enabled ?? false,
    identity_neutralization_mode: antigravity?.identity_neutralization_mode ?? 'exact',
    identity_neutralization_rules: antigravity?.identity_neutralization_rules?.map(rule => ({ ...rule })) ?? [],
  }
  form.value = {
    rate_limit_cooldown_seconds: cfg?.rate_limit_cooldown_seconds ?? null,
    overload_cooldown_seconds: cfg?.overload_cooldown_seconds ?? null,
    batch_concurrency: cfg?.batch_concurrency ?? null,
    probe_concurrency: cfg?.probe_concurrency ?? null,
    score_top_n: cfg?.score_top_n ?? null,
    score_fallback_scan_limit: cfg?.score_fallback_scan_limit ?? null,
    score_weight_manual_priority: scoreWeights?.manual_priority ?? null,
    score_weight_health: scoreWeights?.health ?? null,
    score_weight_probe_freshness: scoreWeights?.probe_freshness ?? null,
    score_weight_quota_remaining: scoreWeights?.quota_remaining ?? null,
    score_weight_latency: scoreWeights?.latency ?? null,
    score_weight_cost_lru: scoreWeights?.cost_lru ?? null,
    probe_freshness_ttl_seconds: scoreRules?.probe_freshness_ttl_seconds ?? null,
    unschedulable_score_cap: scoreRules?.unschedulable_score_cap ?? null,
    probe_failure_penalty: scoreRules?.probe_failure_penalty ?? null,
    request_failure_penalty: scoreRules?.request_failure_penalty ?? null,
    probe_failure_cooldown_threshold: scoreRules?.probe_failure_cooldown_threshold ?? null,
    probing_enabled: cfg?.probing_enabled ?? false,
    account_self_check_enabled: cfg?.account_self_check_enabled ?? false,
    account_self_check_interval_minutes: cfg?.account_self_check_interval_minutes ?? null,
    account_self_check_concurrency: cfg?.account_self_check_concurrency ?? null,
    auto_remove_banned_keys: cfg?.auto_remove_banned_keys ?? false,
    auto_remove_quota_exhausted_keys: cfg?.auto_remove_quota_exhausted_keys ?? false,
    ignore_exhausted_accounts: cfg?.ignore_exhausted_accounts ?? false,
    auto_publish_discovered_models: cfg?.auto_publish_discovered_models === true,
  }

  const duty = cfg?.duty_schedule
  dutyForm.value = {
    enabled: duty?.enabled === true,
    timezone: duty?.timezone?.trim() || 'Asia/Shanghai',
    off_shift_behavior: duty?.off_shift_behavior === 'soft_penalty' ? 'soft_penalty' : 'hard_exclude',
    daily_usage_limit_percent: duty?.daily_usage_limit_percent ?? null,
    shifts: (duty?.shifts ?? []).map((shift, idx) => ({
      id: shift.id || `shift-${idx + 1}`,
      start: formatMinutesToHHMM(shift.start_minute),
      end: formatMinutesToHHMM(shift.end_minute),
    })),
  }

  const ep = cfg?.error_protection
  errorProtectionForm.value = {
    enabled: ep?.enabled === true,
    rules: (ep?.rules ?? []).map((rule, idx) => ({
      id: rule.id || `rule-${idx + 1}`,
      name: rule.name || '',
      enabled: rule.enabled !== false,
      status_codes_text: (rule.status_codes ?? []).join(', '),
      error_codes_text: (rule.error_code_patterns ?? []).join(', '),
      message_patterns_text: (rule.message_patterns ?? []).join(', '),
      cooldown_seconds: rule.cooldown_seconds ?? 600,
      auto_probe_recovery: rule.auto_probe_recovery !== false,
    })),
  }

  const cc = props.currentClaudeConfig
  claudeForm.value = {
    session_control_enabled: cc?.max_sessions !== null,
    max_sessions: cc?.max_sessions ?? undefined,
    session_idle_timeout_minutes: cc?.session_idle_timeout_minutes ?? 5,
    session_id_masking_enabled: cc?.session_id_masking_enabled !== false,
    cache_ttl_override_enabled: cc?.cache_ttl_override_enabled ?? false,
    cache_ttl_override_target: cc?.cache_ttl_override_target ?? 'ephemeral',
    cli_only_enabled: cc?.cli_only_enabled ?? false,
  }
}, { immediate: true })

async function handleSave() {
  const providerId = props.providerId
  const revision = dialogRevision
  loading.value = true
  try {
    const latestProvider = await getProvider(providerId)
    if (!props.modelValue || props.providerId !== providerId || dialogRevision !== revision) return
    const latestAdvanced = latestProvider.pool_advanced
    const existingPoolAdvanced = mergePoolAdvancedPatch(latestAdvanced, {})
    const latestScoreRules = typeof existingPoolAdvanced.score_rules === 'object'
      && existingPoolAdvanced.score_rules !== null
      ? existingPoolAdvanced.score_rules as Record<string, unknown>
      : {}
    const latestScoreWeights = typeof latestScoreRules.weights === 'object'
      && latestScoreRules.weights !== null
      ? latestScoreRules.weights as Record<string, unknown>
      : {}
    const scoreRules = {
      ...latestScoreRules,
      weights: {
        ...latestScoreWeights,
        manual_priority: form.value.score_weight_manual_priority ?? undefined,
        health: form.value.score_weight_health ?? undefined,
        probe_freshness: form.value.score_weight_probe_freshness ?? undefined,
        quota_remaining: form.value.score_weight_quota_remaining ?? undefined,
        latency: form.value.score_weight_latency ?? undefined,
        cost_lru: form.value.score_weight_cost_lru ?? undefined,
      },
      probe_freshness_ttl_seconds: form.value.probe_freshness_ttl_seconds ?? undefined,
      unschedulable_score_cap: form.value.unschedulable_score_cap ?? undefined,
      probe_failure_penalty: form.value.probe_failure_penalty ?? undefined,
      request_failure_penalty: form.value.request_failure_penalty ?? undefined,
      probe_failure_cooldown_threshold: form.value.probe_failure_cooldown_threshold ?? undefined,
    }
    // 合并已有配置（保留 scheduling_presets 等不在此对话框编辑的字段）
    const poolAdvanced = mergePoolAdvancedPatch(existingPoolAdvanced, {
      rate_limit_cooldown_seconds: form.value.rate_limit_cooldown_seconds ?? undefined,
      overload_cooldown_seconds: form.value.overload_cooldown_seconds ?? undefined,
      batch_concurrency: form.value.batch_concurrency ?? undefined,
      probe_concurrency: form.value.probe_concurrency ?? undefined,
      score_top_n: form.value.score_top_n ?? undefined,
      score_fallback_scan_limit: form.value.score_fallback_scan_limit ?? undefined,
      score_rules: scoreRules,
      probing_enabled: form.value.probing_enabled,
      account_self_check_enabled: form.value.account_self_check_enabled,
      account_self_check_interval_minutes: form.value.account_self_check_enabled
        ? (form.value.account_self_check_interval_minutes ?? undefined)
        : undefined,
      account_self_check_concurrency: form.value.account_self_check_enabled
        ? (form.value.account_self_check_concurrency ?? undefined)
        : undefined,
      auto_remove_banned_keys: form.value.auto_remove_banned_keys,
      auto_remove_quota_exhausted_keys: form.value.auto_remove_quota_exhausted_keys,
      ignore_exhausted_accounts: form.value.ignore_exhausted_accounts,
      auto_publish_discovered_models: form.value.auto_publish_discovered_models,
    })

    if (isAntigravity.value) {
      poolAdvanced.antigravity = {
        ...latestAdvanced?.antigravity,
        ...antigravityForm.value,
        tos_pause_seconds: Number(antigravityForm.value.tos_pause_seconds),
        short_retry_max_delay_ms: Number(antigravityForm.value.short_retry_max_delay_ms),
        identity_neutralization_rules: antigravityForm.value.identity_neutralization_rules.map(rule => ({ ...rule })),
      }
    }
    if (dutyForm.value.enabled || latestAdvanced?.duty_schedule) {
      poolAdvanced.duty_schedule = {
        enabled: dutyForm.value.enabled,
        timezone: dutyForm.value.timezone.trim() || 'Asia/Shanghai',
        off_shift_behavior: dutyForm.value.off_shift_behavior,
        shifts: dutyForm.value.shifts.map((shift, idx) => ({
          id: shift.id || `shift-${idx + 1}`,
          start_minute: parseHHMMToMinutes(shift.start),
          end_minute: parseHHMMToMinutes(shift.end),
        })),
        daily_usage_limit_percent: dutyForm.value.daily_usage_limit_percent ?? null,
      }
    }
    if (errorProtectionForm.value.enabled || latestAdvanced?.error_protection) {
      poolAdvanced.error_protection = {
        enabled: errorProtectionForm.value.enabled,
        rules: errorProtectionForm.value.rules.map((rule, idx) => ({
          id: rule.id || `rule-${idx + 1}`,
          name: rule.name.trim() || `rule-${idx + 1}`,
          enabled: rule.enabled,
          status_codes: parseStatusCodes(rule.status_codes_text),
          error_code_patterns: splitCommaPatterns(rule.error_codes_text),
          message_patterns: splitCommaPatterns(rule.message_patterns_text),
          cooldown_seconds: Number(rule.cooldown_seconds) || 600,
          auto_probe_recovery: rule.auto_probe_recovery,
        })),
      }
    }
    const payload: Parameters<typeof updateProvider>[1] = {
      pool_advanced: poolAdvanced as PoolAdvancedConfig,
    }
    if (isClaudeCode.value) {
      const cf = claudeForm.value
      payload.claude_code_advanced = {
        max_sessions: cf.session_control_enabled ? (cf.max_sessions ?? null) : null,
        session_idle_timeout_minutes: cf.session_control_enabled ? cf.session_idle_timeout_minutes : null,
        session_id_masking_enabled: cf.session_id_masking_enabled,
        cache_ttl_override_enabled: cf.cache_ttl_override_enabled,
        cache_ttl_override_target: cf.cache_ttl_override_enabled ? cf.cache_ttl_override_target : undefined,
        cli_only_enabled: cf.cli_only_enabled,
      }
    }
    const updatedProvider = await updateProvider(providerId, payload)
    if (!props.modelValue || props.providerId !== providerId || dialogRevision !== revision) return
    success(t('ui.advancedSettingsSaved'))
    emit('saved', updatedProvider)
    emit('update:modelValue', false)
  } catch (err) {
    showError(parseApiError(err))
  } finally {
    if (dialogRevision === revision) {
      loading.value = false
    }
  }
}

</script>
