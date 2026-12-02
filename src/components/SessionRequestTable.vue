<template>
  <a-table
    :columns="columns"
    :data-source="page.items"
    :loading="loading"
    row-key="id"
    :size="compact ? 'small' : 'middle'"
    :pagination="{
      current: page.page,
      pageSize: page.page_size,
      total: page.total,
      size: 'small',
      showSizeChanger: !compact,
      pageSizeOptions: ['20', '50', '100'],
      showTotal: (t: number) => `共 ${t} 条`,
      onChange: (p: number, s: number) => loadPage(p, s),
    }"
  >
    <template #bodyCell="{ column, record }">
      <template v-if="column.key === 'status'">
        <a-tag :color="statusColor(record.status)">{{ record.status }}</a-tag>
      </template>
      <template v-else-if="column.key === 'tokens'">
        {{ formatNumber(record.total_tokens) }}
        <span style="color: #999; font-size: 12px">
          (入 {{ formatNumber(record.prompt_tokens) }} / 出 {{ formatNumber(record.completion_tokens) }})
        </span>
      </template>
      <template v-else-if="column.key === 'req'">
        <span style="font-family: monospace; font-size: 12px">
          {{ record.method }} {{ record.path }}
        </span>
      </template>
      <template v-else-if="column.key === 'duration'">
        {{ record.duration_ms }} ms
      </template>
      <template v-else-if="column.key === 'actions'">
        <a-button size="small" @click="emit('open-message', record.id)">详情</a-button>
      </template>
    </template>
  </a-table>
</template>

<script setup lang="ts">
import { onMounted, ref, watch } from "vue";
import { message } from "ant-design-vue";
import { listSessionMessages } from "../api";
import type { MessagePage } from "../types";
import { formatNumber, statusColor } from "../utils";

const props = withDefaults(
  defineProps<{
    aggregatorId: number;
    sessionKey: string;
    pageSize?: number;
    /** 内嵌在展开行里：小号表格、隐藏缓存明细与耗时 */
    compact?: boolean;
  }>(),
  { pageSize: 20, compact: false },
);
const emit = defineEmits<{ "open-message": [id: number] }>();

const columns = [
  { title: "时间", dataIndex: "created_at", key: "created_at", width: 160 },
  { title: "计划", dataIndex: "plan_name", key: "plan_name", width: 110 },
  { title: "模型", dataIndex: "model", key: "model", width: 150, ellipsis: true },
  { title: "请求", key: "req", ellipsis: true },
  { title: "状态", key: "status", width: 80 },
  { title: "Token", key: "tokens", width: 220 },
  { title: "耗时", key: "duration", width: 90 },
  { title: "操作", key: "actions", width: 80 },
];

const page = ref<MessagePage>({ total: 0, page: 1, page_size: props.pageSize, items: [] });
const loading = ref(false);

async function loadPage(p = 1, size?: number) {
  loading.value = true;
  try {
    page.value = await listSessionMessages({
      aggregatorId: props.aggregatorId,
      sessionKey: props.sessionKey,
      page: p,
      pageSize: size ?? page.value.page_size,
    });
  } catch (e) {
    message.error(String(e));
  } finally {
    loading.value = false;
  }
}

// 会话变了（展开另一行）回到第 1 页重载
watch(() => [props.aggregatorId, props.sessionKey], () => loadPage(1));
onMounted(() => loadPage(1));
</script>
