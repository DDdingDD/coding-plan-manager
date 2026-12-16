<template>
  <div>
    <a-flex justify="space-between" align="center" style="margin-bottom: 12px" :gap="12" wrap>
      <a-flex :gap="12" align="center">
        <a-typography-title :level="4" style="margin: 0">消息记录</a-typography-title>
        <a-segmented v-model:value="mode" :options="modeOptions" />
      </a-flex>
      <a-flex :gap="8" align="center" wrap>
        <span>实时刷新</span>
        <a-switch v-model:checked="realtime" size="small" />
        <a-select
          v-model:value="filterAgg"
          placeholder="全部聚合器"
          allow-clear
          style="width: 180px"
          :options="aggOptions"
        />
        <a-input-search
          v-if="mode === 'session'"
          v-model:value="search"
          placeholder="搜标题 / 会话 ID 前缀"
          allow-clear
          style="width: 220px"
          @search="reload"
          @change="onSearchChange"
        />
        <a-button @click="reload">刷新</a-button>
        <a-popconfirm title="清空当前筛选范围内的消息记录？" @confirm="doClear">
          <a-button danger>清空</a-button>
        </a-popconfirm>
      </a-flex>
    </a-flex>

    <a-alert v-if="mode === 'session' && sessionPage.pending_backfill > 0" type="info" show-icon style="margin-bottom: 12px">
      <template #message>
        有 {{ formatNumber(sessionPage.pending_backfill) }} 条历史消息尚未归属会话，列表可能不全。
        <a @click="goConfig">到配置页执行「回填会话归属」</a>
      </template>
    </a-alert>

    <a-table
      v-if="mode === 'flat'"
      :columns="columns"
      :data-source="page.items"
      :loading="loading"
      row-key="id"
      size="middle"
      :pagination="{
        current: page.page,
        pageSize: page.page_size,
        total: page.total,
        showSizeChanger: true,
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
          <div v-if="record.cache_read_tokens > 0 || record.cache_creation_tokens > 0" style="color: #95de64; font-size: 12px">
            缓存 读 {{ formatNumber(record.cache_read_tokens) }} / 写 {{ formatNumber(record.cache_creation_tokens) }}
          </div>
        </template>
        <template v-else-if="column.key === 'req'">
          <span style="font-family: monospace; font-size: 12px">
            {{ record.method }} {{ record.path }}
          </span>
        </template>
        <template v-else-if="column.key === 'session'">
          <a-tag
            v-if="record.session_key"
            color="geekblue"
            class="session-tag"
            :title="`${record.session_key}（点击按会话查看）`"
            @click="openSession(record.aggregator_id, record.session_key, 'requests')"
          >
            {{ shortSessionKey(record.session_key) }}
          </a-tag>
          <span v-else style="color: #999">—</span>
        </template>
        <template v-else-if="column.key === 'duration'">
          {{ record.duration_ms }} ms
        </template>
        <template v-else-if="column.key === 'actions'">
          <a-button size="small" @click="openDetail(record.id)">详情</a-button>
        </template>
      </template>
    </a-table>

    <template v-else>
      <a-table
        :columns="sessionColumns"
        :data-source="sessionPage.items"
        :loading="loading"
        :row-key="(r: SessionSummary) => `${r.aggregator_id}:${r.session_key}`"
        v-model:expandedRowKeys="expandedKeys"
        size="middle"
        :scroll="{ x: 1320 }"
        :pagination="{
          current: sessionPage.page,
          pageSize: sessionPage.page_size,
          total: sessionPage.total,
          showSizeChanger: true,
          pageSizeOptions: ['20', '50', '100'],
          showTotal: (t: number) => `共 ${t} 个会话`,
          onChange: (p: number, s: number) => loadSessions(p, s),
        }"
      >
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'title'">
            <a class="session-title" :title="record.title || `会话 ${record.session_key}`" @click="openSession(record.aggregator_id, record.session_key, 'requests')">
              {{ record.title || `会话 ${shortSessionKey(record.session_key)}` }}
            </a>
            <div class="session-sub">{{ shortSessionKey(record.session_key) }}</div>
          </template>
          <template v-else-if="column.key === 'time'">
            {{ formatTimeRange(record.first_at, record.last_at) }}
            <div v-if="spanOf(record)" class="session-sub">跨度 {{ spanOf(record) }}</div>
          </template>
          <template v-else-if="column.key === 'tokens'">
            {{ formatNumber(record.total_tokens) }}
            <span style="color: #999; font-size: 12px">
              (入 {{ formatNumber(record.prompt_tokens) }} / 出 {{ formatNumber(record.completion_tokens) }})
            </span>
            <div v-if="record.cache_read_tokens > 0 || record.cache_creation_tokens > 0" style="color: #95de64; font-size: 12px">
              缓存 读 {{ formatNumber(record.cache_read_tokens) }} / 写 {{ formatNumber(record.cache_creation_tokens) }}
            </div>
          </template>
          <template v-else-if="column.key === 'models'">
            <a-tag v-for="m in record.models" :key="m">{{ m }}</a-tag>
            <span v-if="!record.models.length" style="color: #999">—</span>
          </template>
          <template v-else-if="column.key === 'actions'">
            <a-button size="small" @click="openSession(record.aggregator_id, record.session_key, 'replay')">
              对话回放
            </a-button>
          </template>
        </template>
        <template #expandedRowRender="{ record }">
          <div class="expanded-wrap">
            <SessionRequestTable
              :aggregator-id="record.aggregator_id"
              :session-key="record.session_key"
              :page-size="10"
              compact
              @open-message="openDetail"
            />
          </div>
        </template>
      </a-table>
      <a-typography-text v-if="sessionPage.ungrouped > 0" type="secondary" class="ungrouped-note">
        另有 {{ formatNumber(sessionPage.ungrouped) }} 条请求未识别出会话（多为 count_tokens、鉴权失败等不带会话标识的请求），切到「平铺」可查看。
      </a-typography-text>
    </template>

    <MessageDetailDrawer v-model:open="detailOpen" :message-id="detailId" />
    <SessionDrawer
      v-model:open="sessionOpen"
      :aggregator-id="sessionAggId"
      :session-key="sessionKey"
      :initial-tab="sessionTab"
      @open-message="openDetail"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { message } from "ant-design-vue";
import MessageDetailDrawer from "../components/MessageDetailDrawer.vue";
import SessionDrawer from "../components/SessionDrawer.vue";
import SessionRequestTable from "../components/SessionRequestTable.vue";
import {
  clearMessages,
  listAggregators,
  listMessages,
  listSessions,
  onNewMessage,
} from "../api";
import type { MessagePage, SessionPage, SessionSummary } from "../types";
import { debounce, formatNumber, formatSpan, formatTimeRange, shortSessionKey, statusColor } from "../utils";

// ---------------------------------------------------------------------------
// 两种查看模式：平铺（按时间逐条）/ 按会话（同一任务的请求归在一起），偏好持久化
// ---------------------------------------------------------------------------
type Mode = "flat" | "session";
const MODE_KEY = "cpm.msgMode";
const mode = ref<Mode>(localStorage.getItem(MODE_KEY) === "session" ? "session" : "flat");
const modeOptions = [
  { label: "平铺", value: "flat" },
  { label: "按会话", value: "session" },
];
watch(mode, (v) => localStorage.setItem(MODE_KEY, v));

/** 请求切到其它页面（提示去配置页回填时用；页面切换由 App.vue 掌管） */
const emit = defineEmits<{ navigate: [page: "config"] }>();

const realtime = ref(true);
const filterAgg = ref<number | null>(null);
const aggOptions = ref<{ value: number; label: string }[]>([]);
const loading = ref(false);

// ---------------------------------------------------------------------------
// 平铺
// ---------------------------------------------------------------------------

const columns = [
  { title: "时间", dataIndex: "created_at", key: "created_at", width: 160 },
  { title: "聚合器", dataIndex: "aggregator_name", key: "aggregator_name", width: 110 },
  { title: "计划", dataIndex: "plan_name", key: "plan_name", width: 110 },
  { title: "模型", dataIndex: "model", key: "model", width: 150, ellipsis: true },
  { title: "请求", key: "req", ellipsis: true },
  { title: "会话", key: "session", width: 130 },
  { title: "状态", key: "status", width: 80 },
  { title: "Token", key: "tokens", width: 220 },
  { title: "耗时", key: "duration", width: 90 },
  { title: "操作", key: "actions", width: 80 },
];

const page = ref<MessagePage>({ total: 0, page: 1, page_size: 20, items: [] });

async function loadPage(p = 1, size?: number) {
  loading.value = true;
  try {
    page.value = await listMessages({
      aggregatorId: filterAgg.value,
      page: p,
      pageSize: size ?? page.value.page_size,
    });
  } catch (e) {
    message.error(String(e));
  } finally {
    loading.value = false;
  }
}

// ---------------------------------------------------------------------------
// 按会话
// ---------------------------------------------------------------------------

const search = ref("");
const sessionPage = ref<SessionPage>({ total: 0, page: 1, page_size: 20, items: [], ungrouped: 0, pending_backfill: 0 });
const expandedKeys = ref<string[]>([]);

// 筛选了聚合器后「聚合器」列多余
const sessionColumns = computed(() =>
  [
    { title: "主题", key: "title", width: 320, ellipsis: true },
    { title: "时间范围", key: "time", width: 230 },
    { title: "请求数", dataIndex: "requests", key: "requests", width: 90 },
    { title: "Token", key: "tokens", width: 220 },
    { title: "模型", key: "models", width: 240 },
    { title: "聚合器", dataIndex: "aggregator_name", key: "aggregator_name", width: 110 },
    { title: "操作", key: "actions", width: 110 },
  ].filter((c) => c.key !== "aggregator_name" || filterAgg.value == null),
);

async function loadSessions(p = 1, size?: number) {
  loading.value = true;
  expandedKeys.value = [];
  try {
    sessionPage.value = await listSessions({
      aggregatorId: filterAgg.value,
      search: search.value.trim() || null,
      page: p,
      pageSize: size ?? sessionPage.value.page_size,
    });
  } catch (e) {
    message.error(String(e));
  } finally {
    loading.value = false;
  }
}

const spanOf = (s: SessionSummary) => formatSpan(s.first_at, s.last_at);

/** 清空搜索框时立即刷新（输入后按回车/点搜索按钮才查，避免每敲一字查一次） */
function onSearchChange() {
  if (!search.value.trim()) reload();
}

// ---------------------------------------------------------------------------
// 共用：刷新 / 清空 / 详情 / 会话抽屉
// ---------------------------------------------------------------------------

const reload = () => (mode.value === "session" ? loadSessions(1) : loadPage(1));

watch(mode, reload);
// filterAgg 的 @change 在 select 清空时也会触发；v-model 变化统一刷新（含程序化改动）
watch(filterAgg, reload);

async function doClear() {
  try {
    const n = await clearMessages(filterAgg.value);
    message.success(`已清空 ${n} 条记录`);
    await reload();
  } catch (e) {
    message.error(String(e));
  }
}

const detailOpen = ref(false);
const detailId = ref<number | null>(null);

function openDetail(id: number) {
  detailId.value = id;
  detailOpen.value = true;
}

const sessionOpen = ref(false);
const sessionAggId = ref<number | null>(null);
const sessionKey = ref<string | null>(null);
const sessionTab = ref<"requests" | "replay">("requests");

/** 平铺表的会话标签：切到分组模式后直接打开该会话（不去找它落在第几页） */
function openSession(aggregatorId: number, key: string, tab: "requests" | "replay") {
  sessionAggId.value = aggregatorId;
  sessionKey.value = key;
  sessionTab.value = tab;
  sessionOpen.value = true;
}

function goConfig() {
  emit("navigate", "config");
}

let unlisten: (() => void) | null = null;
onMounted(async () => {
  await reload();
  listAggregators().then((aggs) => {
    aggOptions.value = aggs.map((a) => ({ value: a.id, label: a.name }));
  });
  unlisten = await onNewMessage(
    debounce(() => {
      if (!realtime.value) return;
      if (mode.value === "session") {
        if (sessionPage.value.page === 1) loadSessions(1);
      } else if (page.value.page === 1) {
        loadPage(1);
      }
    }, 1000),
  );
});
onUnmounted(() => unlisten?.());
</script>

<style scoped>
.session-tag {
  cursor: pointer;
}

.session-title {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.session-sub {
  font-size: 12px;
  color: #999;
}

.expanded-wrap {
  padding: 4px 8px 4px 48px;
  background: #fafafa;
}

.ungrouped-note {
  display: block;
  margin-top: 8px;
  font-size: 12px;
}
</style>
