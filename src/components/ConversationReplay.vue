<template>
  <a-spin :spinning="loading">
    <a-alert v-if="error" type="error" :message="error" show-icon />

    <template v-else-if="transcript && resp">
      <a-alert v-if="transcript.note" type="info" :message="transcript.note" show-icon style="margin-bottom: 8px" />

      <div class="replay-toolbar">
        <a-typography-text type="secondary" class="replay-meta">
          基于请求 #{{ transcript.message_id }} · {{ transcript.created_at }} ·
          {{ transcript.model || "未知模型" }} · {{ req ? req.messages.length : 0 }} 条消息
        </a-typography-text>
        <a-flex :gap="0" align="center">
          <a-button type="link" size="small" @click="setAll(true)">全部展开</a-button>
          <a-button type="link" size="small" @click="setAll(false)">全部收起</a-button>
          <a-button type="link" size="small" @click="scrollToEnd">回到最后</a-button>
        </a-flex>
      </div>
      <a-typography-text type="secondary" class="replay-hint">
        取自该会话最后一次主循环请求的完整对话历史（自上次上下文压缩起），不含每轮的时间与 Token；末尾是该次请求的响应。
      </a-typography-text>

      <div v-if="req" class="replay-list">
        <section v-if="req.system.length" class="msg system">
          <div class="msg-head">
            <span class="role-chip system">系统提示词</span>
          </div>
          <div class="msg-body">
            <ReplayBlock
              v-for="(b, j) in req.system"
              :key="`s${j}`"
              :block="b"
              :open="isOpen(`s${j}`, false)"
              @toggle="toggle(`s${j}`, false)"
            />
          </div>
        </section>

        <section v-for="(m, i) in req.messages" :key="i" class="msg" :class="m.role">
          <div class="msg-head">
            <span class="role-chip" :class="m.role">{{ roleLabel(m.role) }}</span>
            <span class="msg-index">#{{ i + 1 }}</span>
          </div>
          <div class="msg-body">
            <ReplayBlock
              v-for="(b, j) in m.blocks"
              :key="j"
              :block="b"
              :open="isOpen(`${i}:${j}`, defaultOpen(m, i, b))"
              @toggle="toggle(`${i}:${j}`, defaultOpen(m, i, b))"
            />
          </div>
        </section>

        <section ref="endEl" class="msg response" :class="{ error: resp.error }">
          <div class="msg-head">
            <span class="role-chip assistant">响应</span>
            <span v-if="resp.usage" class="resp-meta">{{ resp.usage }}</span>
            <span v-if="resp.stop_reason" class="resp-meta">结束：{{ resp.stop_reason }}</span>
            <span v-if="resp.incomplete" class="resp-meta">（落库副本被截断，响应不完整）</span>
          </div>
          <div class="msg-body">
            <div v-if="resp.error" class="resp-error">{{ resp.error }}</div>
            <ReplayBlock
              v-for="(b, j) in resp.blocks"
              :key="j"
              :block="b"
              :open="isOpen(`r${j}`, true)"
              @toggle="toggle(`r${j}`, true)"
            />
            <div v-if="!resp.blocks.length && !resp.error" class="resp-meta">（无响应内容）</div>
          </div>
        </section>
      </div>
    </template>
  </a-spin>
</template>

<script setup lang="ts">
  import { computed, defineComponent, h, nextTick, onMounted, reactive, ref, watch } from "vue";
  import { getSessionTranscript } from "../api";
  import type { TranscriptRow } from "../types";
  import {
    parseRequestBody,
    parseResponseBody,
    type ContentBlock,
    type ParsedRequest,
    type ReplayMessage,
    type ReplayRole,
  } from "../sse";

  const props = defineProps<{ aggregatorId: number; sessionKey: string }>();

  const transcript = ref<TranscriptRow | null>(null);
  const loading = ref(false);
  const error = ref("");
  const endEl = ref<HTMLElement | null>(null);

  const req = computed<ParsedRequest | null>(() =>
    transcript.value ? parseRequestBody(transcript.value.request_body) : null,
  );
  const resp = computed(() =>
    transcript.value ? parseResponseBody(transcript.value.response_body) : null,
  );

  async function load() {
    const seq = ++loadSeq;
    loading.value = true;
    error.value = "";
    transcript.value = null;
    try {
      const t = await getSessionTranscript(props.aggregatorId, props.sessionKey);
      if (seq !== loadSeq) return;
      if (!parseRequestBody(t.request_body)) {
        error.value = `请求 #${t.message_id} 的请求体不是可解析的 JSON（可能已损坏），无法回放`;
        return;
      }
      transcript.value = t;
      setAll(null);
      await nextTick();
      scrollToEnd();
    } catch (e) {
      if (seq === loadSeq) error.value = String(e);
    } finally {
      if (seq === loadSeq) loading.value = false;
    }
  }
  let loadSeq = 0;
  onMounted(load);
  watch(() => [props.aggregatorId, props.sessionKey], load);

  // ---------------------------------------------------------------------------
  // 展开状态：默认规则（近期消息的短文本展开，其余收起）+ 逐块覆盖 + 全局开关
  // ---------------------------------------------------------------------------

  /** 超过此长度的文本默认收起（大会话里全是系统提醒/工具输出的长文本，一次进 DOM 会卡） */
  const AUTO_OPEN_CHARS = 8_000;
  /** 只有最后 N 条消息的文本默认展开，更早的收起 */
  const AUTO_OPEN_RECENT = 30;

  const allOpen = ref<boolean | null>(null);
  const overrides = reactive<Record<string, boolean>>({});

  function defaultOpen(m: ReplayMessage, index: number, b: ContentBlock): boolean {
    if (m.role === "user" && b.kind === "tool_result") return false;
    if (b.kind === "text") {
      const n = req.value?.messages.length ?? 0;
      return b.text.length <= AUTO_OPEN_CHARS && index >= n - AUTO_OPEN_RECENT;
    }
    return false;
  }

  function isOpen(key: string, def: boolean): boolean {
    return key in overrides ? overrides[key] : (allOpen.value ?? def);
  }

  function toggle(key: string, def: boolean) {
    overrides[key] = !isOpen(key, def);
  }

  function setAll(v: boolean | null) {
    allOpen.value = v;
    for (const k of Object.keys(overrides)) delete overrides[k];
  }

  function roleLabel(role: ReplayRole): string {
    return (
      { system: "系统", user: "用户", assistant: "助手", tool: "工具", other: "消息" } as Record<ReplayRole, string>
    )[role];
  }

  function scrollToEnd() {
    endEl.value?.scrollIntoView({ block: "end" });
  }

  // 单个内容块：头部为开关，正文只在展开时进 DOM
  const ReplayBlock = defineComponent({
    props: { block: { type: Object as () => ContentBlock, required: true }, open: Boolean },
    emits: ["toggle"],
    setup(p, { emit }) {
      const size = (s: string) => (s.length ? `${s.length.toLocaleString()} 字` : "空");
      const label = computed(() => {
        const b = p.block;
        switch (b.kind) {
          case "text":
            return `文本 · ${size(b.text)}`;
          case "thinking":
            return `思考 · ${size(b.text)}`;
          case "tool_use":
            return `工具调用 · ${b.name || "（未知工具）"}`;
          case "tool_result":
            return `${b.is_error ? "工具结果（出错）" : "工具结果"} · ${size(b.content)}`;
          case "image":
            return `图片${b.media_type ? ` · ${b.media_type}` : ""}`;
        }
      });
      return () => {
        const b = p.block;
        const head = () =>
          h(
            "button",
            {
              type: "button",
              class: ["block-head", { open: p.open, clickable: b.kind !== "image" }],
              onClick: () => b.kind !== "image" && emit("toggle"),
            },
            [
              h("span", { class: "block-label" }, label.value),
              b.kind === "image" ? null : h("span", { class: "chevron" }, p.open ? "▴" : "▾"),
            ],
          );
        if (b.kind === "image") return h("div", { class: "block image" }, [head()]);
        const body = () => {
          if (!p.open) return null;
          const text =
            b.kind === "text"
              ? b.text
              : b.kind === "thinking"
                ? b.text
                : b.kind === "tool_use"
                  ? b.input
                  : b.content;
          return h("pre", { class: "block-body" }, text || "（空）");
        };
        return h("div", { class: ["block", b.kind, { error: b.kind === "tool_result" && b.is_error }] }, [head(), body()]);
      };
    },
  });
</script>

<style scoped>
  .replay-toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 4px;
  }

  .replay-meta,
  .replay-hint {
    display: block;
    font-size: 12px;
  }

  .replay-hint {
    margin-bottom: 10px;
  }

  .replay-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .msg {
    padding: 8px 12px;
    background: #fff;
    border: 1px solid #f0f0f0;
    border-left: 3px solid #d9d9d9;
    border-radius: 6px;
  }

  .msg.user {
    border-left-color: #1677ff;
  }

  .msg.assistant,
  .msg.response {
    border-left-color: #52c41a;
  }

  .msg.response.error {
    border-left-color: #ff4d4f;
  }

  .msg.system {
    background: #fafafa;
  }

  .msg-head {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 8px;
    align-items: center;
    margin-bottom: 4px;
  }

  .role-chip {
    padding: 0 6px;
    font-size: 11px;
    line-height: 18px;
    color: #595959;
    background: #f5f5f5;
    border-radius: 4px;
  }

  .role-chip.user {
    color: #1677ff;
    background: #e6f4ff;
  }

  .role-chip.assistant {
    color: #389e0d;
    background: #f6ffed;
  }

  .msg-index,
  .resp-meta {
    font-size: 12px;
    color: #8c8c8c;
  }

  .msg-body {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  :deep(.block) {
    border-radius: 4px;
  }

  :deep(.block-head) {
    display: flex;
    gap: 6px;
    align-items: center;
    width: 100%;
    padding: 2px 6px;
    font: inherit;
    font-size: 12px;
    color: #595959;
    text-align: left;
    cursor: default;
    background: transparent;
    border: 0;
  }

  :deep(.block-head.clickable) {
    cursor: pointer;
  }

  :deep(.block-head.clickable:hover) {
    background: rgba(0, 0, 0, 0.04);
  }

  :deep(.block.open) {
    background: #fafafa;
  }

  :deep(.block.thinking .block-head) {
    color: #722ed1;
  }

  :deep(.block.tool_use .block-head) {
    color: #d46b08;
  }

  :deep(.block.error .block-head) {
    color: #ff4d4f;
  }

  :deep(.block-label) {
    overflow-wrap: anywhere;
  }

  :deep(.chevron) {
    margin-left: auto;
    color: #bfbfbf;
  }

  :deep(.block-body) {
    padding: 6px 8px;
    margin: 0;
    font: inherit;
    font-size: 12px;
    line-height: 1.6;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  :deep(.block.thinking .block-body) {
    color: #722ed1;
  }

  :deep(.block.tool_use .block-body),
  :deep(.tool_result .block-body) {
    font-family: monospace;
    font-size: 12px;
  }

  .resp-error {
    padding: 6px 8px;
    font-size: 12px;
    color: #cf1322;
    white-space: pre-wrap;
    background: #fff1f0;
    border-radius: 4px;
  }
</style>
