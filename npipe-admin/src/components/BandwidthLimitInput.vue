<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import Input from '@/components/ui/Input.vue'
import Select from '@/components/ui/Select.vue'
import { joinBandwidthLimit, splitBandwidthLimit, type BandwidthUnit } from '@/utils/bandwidth'

/**
 * 限速编辑。值为 KiB/s：0 = 不限速；null = 使用玩家默认（需 allowDefault）；
 * undefined = 选择了自定义但数值无效，由父组件提示。
 */
const props = defineProps<{
  modelValue: number | null | undefined
  allowDefault?: boolean
  invalid?: boolean
}>()

const emit = defineEmits<{ 'update:modelValue': [value: number | null | undefined] }>()

const { t } = useI18n()

type Mode = 'default' | 'unlimited' | 'custom'
const mode = ref<Mode>('unlimited')
const amount = ref('')
const unit = ref<BandwidthUnit>('MB')
// 自己发出的值回流时不重新拆分，避免输入 1024 KB 时被改写成 1 MB
let lastEmitted: number | null | undefined | symbol = Symbol('none')

function syncFromValue(value: number | null | undefined) {
  if (value === lastEmitted) return
  lastEmitted = Symbol('none')
  if (value === undefined) {
    mode.value = 'custom'
    return
  }
  if (value === null) {
    mode.value = props.allowDefault ? 'default' : 'unlimited'
    return
  }
  if (value === 0) {
    mode.value = 'unlimited'
    return
  }
  mode.value = 'custom'
  const parts = splitBandwidthLimit(value)
  amount.value = parts.amount
  unit.value = parts.unit
}

watch(() => props.modelValue, syncFromValue, { immediate: true })

function emitValue() {
  let value: number | null | undefined
  if (mode.value === 'default') value = null
  else if (mode.value === 'unlimited') value = 0
  else value = joinBandwidthLimit(amount.value, unit.value)
  lastEmitted = value
  emit('update:modelValue', value)
}

function onMode(value: string) {
  mode.value = value as Mode
  emitValue()
}

const modeOptions = computed(() => [
  ...(props.allowDefault ? [{ value: 'default', label: t('bandwidth.usePlayerDefault') }] : []),
  { value: 'unlimited', label: t('bandwidth.unlimited') },
  { value: 'custom', label: t('bandwidth.custom') },
])
</script>

<template>
  <div class="space-y-2">
    <Select :model-value="mode" @update:model-value="onMode">
      <option v-for="opt in modeOptions" :key="opt.value" :value="opt.value">{{ opt.label }}</option>
    </Select>
    <div v-if="mode === 'custom'" class="flex gap-2">
      <div class="min-w-0 flex-1">
        <Input
          :model-value="amount"
          type="number"
          min="0"
          step="any"
          :invalid="invalid"
          :placeholder="t('bandwidth.amountPlaceholder')"
          @update:model-value="amount = $event; emitValue()"
        />
      </div>
      <div class="w-28">
        <Select :model-value="unit" @update:model-value="unit = $event as BandwidthUnit; emitValue()">
          <option value="KB">KB/s</option>
          <option value="MB">MB/s</option>
        </Select>
      </div>
    </div>
  </div>
</template>
