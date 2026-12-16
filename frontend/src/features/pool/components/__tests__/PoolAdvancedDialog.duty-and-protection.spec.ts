import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createApp, defineComponent, h, nextTick, ref, type App } from 'vue'
import type { PoolAdvancedConfig } from '@/api/endpoints/types/provider'
import PoolAdvancedDialog from '../PoolAdvancedDialog.vue'

const api = vi.hoisted(() => ({ getProvider: vi.fn(), updateProvider: vi.fn() }))
vi.mock('@/api/endpoints', () => api)
vi.mock('@/composables/useToast', () => ({ useToast: () => ({ success: vi.fn(), error: vi.fn() }) }))

const mounted: Array<{ app: App, root: HTMLElement }> = []

async function settle() {
  for (let i = 0; i < 4; i++) {
    await Promise.resolve()
    await nextTick()
  }
}

function mountDialog(providerType = 'codex', currentConfig: PoolAdvancedConfig | null = null) {
  const root = document.createElement('div')
  document.body.appendChild(root)
  const open = ref(false)
  const app = createApp(defineComponent({
    setup() {
      void nextTick(() => { open.value = true })
      return () => h(PoolAdvancedDialog, {
        modelValue: open.value,
        providerId: 'provider-1',
        providerType,
        currentConfig,
        'onUpdate:modelValue': (v: boolean) => { open.value = v },
      })
    },
  }))
  app.mount(root)
  mounted.push({ app, root })
}

function button(text: string) {
  const result = [...document.body.querySelectorAll<HTMLButtonElement>('button')]
    .find(el => el.textContent?.trim() === text)
  expect(result).toBeDefined()
  return result!
}

function setInput(id: string, value: string) {
  const input = document.getElementById(id) as HTMLInputElement | null
  expect(input).not.toBeNull()
  input!.value = value
  input!.dispatchEvent(new Event('input', { bubbles: true }))
}

beforeEach(() => {
  api.getProvider.mockReset().mockResolvedValue({
    id: 'provider-1',
    pool_advanced: { scheduling_presets: ['lru'] },
  })
  api.updateProvider.mockReset().mockResolvedValue({ id: 'provider-1' })
})

afterEach(() => {
  for (const { app, root } of mounted.splice(0)) {
    app.unmount()
    root.remove()
  }
  document.body.innerHTML = ''
})

describe('PoolAdvancedDialog duty schedule and error protection', () => {
  it('configures duty shifts, daily cap, and error auto-freeze rules while preserving existing pool_advanced fields', async () => {
    mountDialog('codex')
    await settle()

    const dutySwitch = document.getElementById('pool-duty-schedule-enabled')!
    expect(dutySwitch.getAttribute('aria-checked')).toBe('false')
    dutySwitch.click()
    await settle()

    setInput('pool-duty-timezone', 'Asia/Shanghai')
    setInput('pool-duty-daily-limit', '80')
    button('添加班次').click()
    await settle()
    setInput('pool-duty-shift-start-0', '09:00')
    setInput('pool-duty-shift-end-0', '22:00')

    const epSwitch = document.getElementById('pool-error-protection-enabled')!
    expect(epSwitch.getAttribute('aria-checked')).toBe('false')
    epSwitch.click()
    await settle()

    button('添加冻结规则').click()
    await settle()
    setInput('pool-ep-name-0', 'Risk Hold')
    setInput('pool-ep-status-0', '403, 429')
    setInput('pool-ep-codes-0', 'account_risk')
    setInput('pool-ep-messages-0', 'temporarily restricted')
    setInput('pool-ep-cooldown-0', '900')

    button('保存').click()
    await settle()

    expect(api.updateProvider).toHaveBeenCalledOnce()
    const saved = api.updateProvider.mock.calls[0]![1].pool_advanced
    expect(saved.scheduling_presets).toEqual(['lru'])
    expect(saved.duty_schedule).toEqual({
      enabled: true,
      timezone: 'Asia/Shanghai',
      off_shift_behavior: 'hard_exclude',
      shifts: [{ id: 'shift-1', start_minute: 540, end_minute: 1320 }],
      daily_usage_limit_percent: 80,
    })
    expect(saved.error_protection).toEqual({
      enabled: true,
      rules: [{
        id: 'rule-1',
        name: 'Risk Hold',
        enabled: true,
        status_codes: [403, 429],
        error_code_patterns: ['account_risk'],
        message_patterns: ['temporarily restricted'],
        cooldown_seconds: 900,
        auto_probe_recovery: true,
      }],
    })
  })
})
