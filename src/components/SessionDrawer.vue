<template>
  <a-drawer
    :open="open"
    width="920"
    :title="drawerTitle"
    @update:open="(v: boolean) => emit('update:open', v)"
  >
    <a-spin :spinning="loading">
      <template v-if="session">
        <a-descriptions :column="3" size="small" bordered style="margin-bottom: 12px">
          <a-descriptions-item label="会话 ID" :span="2">
            <a-flex align="center" :gap="4">
              <a-typography-text code :title="session.session_key" class="key-text">
                {{ session.session_key }}
              </a-typography-text>
              <a-tooltip title="复制会话 ID">
                <a-button
                  type="text"
                  size="small"
                  @click="copyText(session.session_key, '会话 ID 已复制')"
                >
                  <CopyOutlined />
                </a-button>
              </a-tooltip>
            </a-flex>
          </a-descriptions-item>
          <a-descriptions-item label="聚合器">
            {{ session.aggregator_name ?? `#${session.aggregator_id}` }}
          </a-descriptions-item>
          <a-descriptions-item label="时间范围" :span="2">
            {{ formatTimeRange(session.first_at, session.last_at) }}
            <a-typography-text v-if="span" type="secondary" style="margin-left: 6px">
              跨度 {{ span }}
            </a-typography-text>
          </a-descriptions-item>
          <a-descriptions-item label="请求数">{{ formatNumber(session.requests) }}</a-descriptions-item>
          <a-descriptions-item label="Token" :span="3">
            总 {{ formatNumber(session.total_tokens) }}｜入 {{ formatNumber(session.prompt_tokens) }}｜出
            {{ formatNumber(session.completion_tokens) }}
            <span v-if="session.cache_read_tokens > 0 || session.cache_creation_tokens > 0" style="color: #389e0d">
              ｜缓存读 {{ formatNumber(session.cache_read_tokens) }}｜缓存写
              {{ formatNumber(session.cache_creation_tokens) }}
            </span>
          </a-descriptions-item>
          <a-descriptions-item label="模型" :span="3">
            <a-tag v-for="m in session.models" :key="m">{{ m }}</a-tag>
            <span v-if="!session.models.length" style="color: #999">（未知）</span>
          </a-descriptions-item>
        </a-descriptions>

        <a-tabs v-model:activeKey="tab">
          <a-tab-pane key="requests" tab="请求清单">
            <SessionRequestTable
              v-if="tab === 'requests'"
              :aggregator-id="session.aggregator_id"
              :session-key="session.session_key"
              @open-message="(id: number) => emit('open-message', id)"
            />
          </a-tab-pane>
          <a-tab-pane key="replay" tab="对话回放">
            <ConversationReplay
              v-if="tab === 'replay'"
              :aggregator-id="session.aggregator_id"
              :session-key="session.session_key"
            />
          </a-tab-pane>
        </a-tabs>
      </template>
    </a-spin>
  </a-drawer>
</template>

<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { CopyOutlined } from "@ant-design/icons-vue";
import { message } from "ant-design-vue";
import { getSession } from "../api";
import type { SessionSummary } from "../types";
import { copyText, formatNumber, formatSpan, formatTimeRange, shortSessionKey } from "../utils";
import ConversationReplay from "./ConversationReplay.vue";
import SessionRequestTable from "./SessionRequestTable.vue";

const props = defineProps<{
  open: boolean;
  aggregatorId: number | null;
  sessionKey: string | null;
  /** 打开时停在哪个 tab */
  initialTab?: "requests" | "replay";
}>();
const emit = defineEmits<{
  "update:open": [value: boolean];
  "open-message": [id: number];
}>();

const session = ref<SessionSummary | null>(null);
const loading = ref(false);
const tab = ref<"requests" | "replay">(props.initialTab ?? "requests");

const drawerTitle = computed(() =>
  session.value?.title
    ? `会话：${session.value.title}`
    : `会话 ${shortSessionKey(session.value?.session_key ?? props.sessionKey ?? "")}`,
);
const span = computed(() =>
  session.value ? formatSpan(session.value.first_at, session.value.last_at) : "",
);

// 序号防快速切换时旧结果覆盖新结果
let loadSeq = 0;
watch(
  () => [props.open, props.aggregatorId, props.sessionKey] as const,
  async ([open, aggId, key]) => {
    if (!open || aggId == null || !key) return;
    const seq = ++loadSeq;
    tab.value = props.initialTab ?? "requests";
    session.value = null;
    loading.value = true;
    try {
      const s = await getSession(aggId, key);
      if (seq === loadSeq) session.value = s;
    } catch (e) {
      message.error(String(e));
    } finally {
      if (seq === loadSeq) loading.value = false;
    }
  },
  { immediate: true },
);
</script>

<style scoped>
.key-text {
  overflow-wrap: anywhere;
}
</style>
