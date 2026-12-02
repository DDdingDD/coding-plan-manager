<template>
  <a-drawer
    :open="open"
    width="760"
    :title="`消息 #${messageId ?? ''}`"
    @update:open="(v: boolean) => emit('update:open', v)"
  >
    <a-spin :spinning="loading">
      <template v-if="detail">
        <a-descriptions :column="2" size="small" bordered style="margin-bottom: 16px">
          <a-descriptions-item label="时间">{{ detail.created_at }}</a-descriptions-item>
          <a-descriptions-item label="状态">
            <a-tag :color="statusColor(detail.status)">{{ detail.status }}</a-tag>
          </a-descriptions-item>
          <a-descriptions-item label="聚合器">
            {{ detail.aggregator_name ?? `#${detail.aggregator_id}` }}
          </a-descriptions-item>
          <a-descriptions-item label="Coding Plan">
            {{ detail.plan_name ?? "（未使用）" }}
          </a-descriptions-item>
          <a-descriptions-item label="会话" :span="2">
            <a-tag v-if="detail.session_key" color="geekblue" class="session-tag" :title="detail.session_key">
              {{ shortSessionKey(detail.session_key) }}
            </a-tag>
            <span v-else style="color: #999">（请求体里没有会话标识）</span>
          </a-descriptions-item>
          <a-descriptions-item label="请求" :span="2">
            <span class="wrap-value monospace">{{ detail.method }} {{ detail.path }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="模型" :span="2">
            <span class="wrap-value">{{ detail.model || "（未知）" }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="Token" :span="2">
            总 {{ formatNumber(detail.total_tokens) }}｜入 {{ formatNumber(detail.prompt_tokens) }}｜出
            {{ formatNumber(detail.completion_tokens) }}
            <span v-if="detail.cache_read_tokens > 0 || detail.cache_creation_tokens > 0" style="color: #389e0d">
              ｜缓存读 {{ formatNumber(detail.cache_read_tokens) }}｜缓存写
              {{ formatNumber(detail.cache_creation_tokens) }}
            </span>
          </a-descriptions-item>
          <a-descriptions-item label="耗时">{{ detail.duration_ms }} ms</a-descriptions-item>
        </a-descriptions>

        <MessageSequence :message="detail" @open-body="openBody" />

        <div ref="bodySection" class="body-section">
          <a-tabs v-model:activeKey="activeBodyTab">
            <a-tab-pane key="req" tab="请求体">
              <pre class="body-view">{{ prettyJson(detail.request_body) || "（无已记录的请求体）" }}</pre>
            </a-tab-pane>
            <a-tab-pane key="resp" tab="响应体">
              <pre class="body-view">{{ prettyJson(detail.response_body) || "（无已记录的响应体）" }}</pre>
            </a-tab-pane>
          </a-tabs>
        </div>
      </template>
    </a-spin>
  </a-drawer>
</template>

<script setup lang="ts">
import { nextTick, ref, watch } from "vue";
import { message } from "ant-design-vue";
import MessageSequence from "./MessageSequence.vue";
import { getMessage } from "../api";
import type { MessageRow } from "../types";
import { formatNumber, prettyJson, shortSessionKey, statusColor } from "../utils";

const props = defineProps<{ open: boolean; messageId: number | null }>();
const emit = defineEmits<{ "update:open": [value: boolean] }>();

const detail = ref<MessageRow | null>(null);
const loading = ref(false);
const activeBodyTab = ref<"req" | "resp">("req");
const bodySection = ref<HTMLElement | null>(null);

// 每次打开按 id 拉全量（请求/响应体可能很大，列表不搬运）；序号防快速切换时旧结果覆盖新结果
let loadSeq = 0;
watch(
  () => [props.open, props.messageId] as const,
  async ([open, id]) => {
    if (!open || id == null) return;
    const seq = ++loadSeq;
    activeBodyTab.value = "req";
    detail.value = null;
    loading.value = true;
    try {
      const d = await getMessage(id);
      if (seq === loadSeq) detail.value = d;
    } catch (e) {
      message.error(String(e));
    } finally {
      if (seq === loadSeq) loading.value = false;
    }
  },
  { immediate: true },
);

async function openBody(kind: "req" | "resp") {
  activeBodyTab.value = kind;
  await nextTick();
  const section = bodySection.value;
  section?.scrollIntoView({ block: "nearest" });
  section
    ?.querySelector<HTMLElement>('[role="tab"][aria-selected="true"]')
    ?.focus({ preventScroll: true });
}
</script>

<style scoped>
.wrap-value {
  overflow-wrap: anywhere;
}

.monospace {
  font-family: monospace;
}

.body-section {
  scroll-margin-top: 12px;
}

.body-view {
  background: #fafafa;
  border: 1px solid #f0f0f0;
  border-radius: 6px;
  padding: 12px;
  max-height: 480px;
  overflow: auto;
  font-size: 12px;
  white-space: pre-wrap;
  word-break: break-all;
}
</style>
