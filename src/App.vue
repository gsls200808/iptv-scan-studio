<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { listen } from "@tauri-apps/api/event";
import { convertFileSrc } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import * as api from "./api";
import type { CastEntry, CastServerInfo, DlnaDevice, EnvInfo, Progress, ScanItem } from "./types";

const env = ref<EnvInfo | null>(null);
const mode = ref<"blind" | "playlist">("blind");
const expressions = ref<string[]>(["http://39.134.52.153/PLTV/88888888/224/322122(5001-7999)/index.m3u8"]);
const estimate = ref(0);
const playlistSources = ref<string[]>([""]);
const playlistTotal = ref(0);
const playlistSample = ref<{ name: string; url: string }[]>([]);
const playlistSourceCount = computed(
  () => playlistSources.value.filter((s) => s.trim()).length,
);
const concurrency = ref(32);
const timeoutMs = ref(8000);
const maxUrls = ref(20000);
const autoCapture = ref(true);
const autoRecognize = ref(true);
const useOcr = ref(true);
const running = ref(false);
const progress = ref<Progress | null>(null);
const itemMap = reactive<Record<number, ScanItem>>({});
const filter = ref("valid");
const query = ref("");
const preferOriginal = ref(false);
const qualityOptions = [
  { value: "SD", label: "标清" },
  { value: "HD", label: "高清" },
  { value: "4K", label: "4K" },
  { value: "8K", label: "8K" },
];
const qualityFilter = ref<string[]>([]);
const exportQualities = ref<string[]>([]);
const preview = ref<ScanItem | null>(null);
const toast = ref("");
let toastTimer: number | undefined;
const unlisteners: Array<() => void> = [];

type PresetSegment = { label: string; value: string };
// value 直接可扫；segments 表示需要再选一段具体区间
type PresetSource = { label: string; value?: string; segments?: PresetSegment[] };
type ProvincePreset = { label: string; sources: PresetSource[] };

// 辽宁电信 327 个频道分布在 239.33.0-5.1-240 与端口 20030-24580 上，
// 单条表达式上限 2 万，按「第 3 段 + 端口段」拆成 336 条以完整覆盖。
function buildLiaoningTelecom(): PresetSegment[] {
  const items: PresetSegment[] = [];
  const span = 82;
  for (const seg of [0, 1, 2, 3, 4, 5]) {
    for (let start = 20030; start <= 24580; start += span) {
      const end = Math.min(start + span - 1, 24580);
      items.push({
        label: `239.33.${seg}.x · 端口 ${start}-${end}`,
        value: `rtp://239.33.${seg}.(1-240):(${start}-${end})`,
      });
    }
  }
  return items;
}

const presets: ProvincePreset[] = [
  {
    label: "北京",
    sources: [
      {
        label: "北京移动 · 单播 PLTV",
        value:
          "http://221.179.217.9//otttv.bj.chinamobile.com/PLTV/88888888/224/3221226(000-999)/1.m3u8",
      },
    ],
  },
  {
    label: "天津",
    sources: [
      { label: "天津电信 · 组播", value: "rtp://239.5.(0-1).(1-169):5000" },
      { label: "天津联通 · 组播", value: "rtp://225.1.(1-2).(2-247):5002" },
    ],
  },
  {
    label: "山西",
    sources: [
      { label: "山西长治电信 · 组播", value: "rtp://239.1.1.(1-125):(8001-8125)" },
    ],
  },
  {
    label: "内蒙古",
    sources: [
      { label: "内蒙古电信 · 组播", value: "rtp://239.29.(0-1).(1-212):(5000-5001)" },
    ],
  },
  {
    label: "辽宁",
    sources: [
      {
        label: "辽宁移动 · 单播域名源",
        value:
          "http://hwottcdn.ln.chinamobile.com/PLTV/11/224/322122(5001-7999)/index.m3u8",
      },
      {
        label: "辽宁移动 · 单播 IP 源",
        value: "http://39.134.52.153/PLTV/88888888/224/322122(5001-7999)/index.m3u8",
      },
      {
        label: "辽宁移动 · 组播",
        segments: [
          { label: "A 段 · 端口 20010-20086", value: "rtp://232.11.0.(41-254):(20010-20086)" },
          { label: "B 段 · 端口 20087-20163", value: "rtp://232.11.0.(41-254):(20087-20163)" },
          { label: "C 段 · 端口 20164-20239", value: "rtp://232.11.0.(41-254):(20164-20239)" },
        ],
      },
      { label: "辽宁联通 · 组播", value: "rtp://232.0.0.(1-252):1234" },
      { label: "辽宁电信 · 组播", segments: buildLiaoningTelecom() },
    ],
  },
  {
    label: "吉林",
    sources: [{ label: "吉林电信 · 组播", value: "rtp://239.37.(0-1).(1-254):5540" }],
  },
  {
    label: "黑龙江",
    sources: [
      { label: "黑龙江联通 · 组播", value: "rtp://229.58.190.(1-214):5000" },
      { label: "黑龙江移动 · 组播", value: "rtp://239.0.(0-2).(4-99):5140" },
    ],
  },
  {
    label: "上海",
    sources: [
      {
        label: "上海电信 · 单播 tsfile",
        value: "http://58.34.204.67:9901/tsfile/live/(0001-1020)_1.m3u8",
      },
      { label: "上海移动 · 组播", value: "rtp://225.0.(0-1).(1-237):6140" },
      { label: "上海联通 · 组播", value: "rtp://238.200.200.(7-217):5540" },
    ],
  },
  {
    label: "江苏",
    sources: [
      {
        label: "江苏移动 · 单播魔百盒 4",
        value:
          "http://ott.mobaibox.com/PLTV/4/224/322122(5500-8900)/index.m3u8",
      },
      {
        label: "江苏移动 · 单播魔百盒 3",
        value:
          "http://ott.mobaibox.com/PLTV/3/224/322122(5700-7500)/index.m3u8",
      },
      {
        label: "江苏移动 · 单播 PLTV",
        value: "http://223.110.235.36/ott.js.chinamobile.com/PLTV/3/224/322122(7600-8000)/index.m3u8",
      },
    ],
  },
  {
    label: "浙江",
    sources: [{ label: "浙江电信 · 组播", value: "rtp://233.50.(200-202).(4-248):5140" }],
  },
  {
    label: "福建",
    sources: [
      {
        label: "福建电信 · 单播 PLTV",
        value: "http://27.148.240.185/PLTV/88888888/224/322122(6700-7410)/1.m3u8",
      },
      { label: "福建电信 · 组播", value: "rtp://239.61.(4-5).(1-217):1025" },
      { label: "福建联通 · 组播", value: "rtp://239.255.40.(2-165):8208" },
    ],
  },
  {
    label: "山东",
    sources: [
      {
        label: "山东移动 · 单播 CHANNEL",
        value: "http://ucdn.sd.chinamobile.com:8089/00/SNM/CHANNEL00000(076-666)/index.m3u8",
      },
      { label: "山东电信 · 组播", value: "rtp://239.21.(1-2).(1-254):5002" },
      { label: "山东青岛联通 · 组播", value: "rtp://239.253.254.(1-254):8000" },
      { label: "山东烟台联通 · 组播", value: "rtp://239.253.248.(4-254):8000" },
    ],
  },
  {
    label: "河南",
    sources: [
      {
        label: "河南移动 · 单播域名源",
        value:
          "http://iptv.cdn.ha.chinamobile.com/PLTV/88888888/224/322122(6300-7400)/index.m3u8",
      },
      {
        label: "河南移动 · 单播 tsfile",
        value:
          "http://39.165.39.49:19901/tsfile/live/(1000-1200)_1.m3u8?key=txiptv&playlive=0&authid=0",
      },
      { label: "河南电信 · 组播", value: "rtp://239.16.10.(1-244):2000" },
    ],
  },
  {
    label: "湖北",
    sources: [
      {
        label: "湖北电信 · 单播 tsfile",
        value: "http://59.173.243.210:9901/tsfile/live/(0001-1040)_1.m3u8",
      },
    ],
  },
  {
    label: "湖南",
    sources: [
      { label: "湖南移动 · 组播", value: "rtp://239.1.(0-1).(1-249):1025" },
      { label: "湖南电信 · 组播 1234", value: "rtp://239.76.(245-248).(2-254):1234" },
      { label: "湖南电信 · 组播 9000", value: "rtp://239.76.(252-255).(2-254):9000" },
    ],
  },
  {
    label: "广东",
    sources: [
      {
        label: "广东 IPTV · 单播 se_idx",
        value:
          "http://116.199.5.58:8114/index.m3u8?3Fsv_chan_hls_se_idx=(1-60)&FvSeid=1&Fsv_ctype=LIVES&Fsv_otype=1&Provider_id=&Pcontent_id=.m3u8",
      },
      { label: "广东电信 · 组播", value: "rtp://239.77.(0-1).(1-255):5146" },
    ],
  },
  {
    label: "广西",
    sources: [
      {
        label: "广西移动 · 单播 PLTV",
        value: "http://36.159.12.236/PLTV/88888888/224/3221226(000-999)/index.m3u8",
      },
      { label: "广西电信 · 组播", value: "rtp://239.81.0.(2-253):4056" },
    ],
  },
  {
    label: "海南",
    sources: [{ label: "海南电信 · 组播", value: "rtp://239.253.64.(1-254):5140" }],
  },
  {
    label: "重庆",
    sources: [
      {
        label: "重庆联通 · 单播 RTSP",
        value:
          "rtsp://123.147.112.17:8089/04000001/0100000000400000000000000000(0001-0999)",
      },
      { label: "重庆移动 · 组播", value: "rtp://239.253.112.(1-92):9000" },
      { label: "重庆联通 · 组播", value: "rtp://225.0.4.(12-220):7980" },
    ],
  },
  {
    label: "四川",
    sources: [{ label: "四川联通 · 组播", value: "rtp://239.0.0.(1-201):5140" }],
  },
  {
    label: "贵州",
    sources: [
      {
        label: "贵州移动 · 单播 PLTV",
        value:
          "http://cdnrrs.gz.chinamobile.com/PLTV/88888888/224/322122(5600-6400)/1/index.m3u8?fmt=ts2hls",
      },
      { label: "贵州电信 · 组播", value: "rtp://238.255.2.(1-224):5999" },
      { label: "贵州移动 · 组播", value: "rtp://239.10.(1-2).(2-233):5599" },
      { label: "贵州广电 · 组播", value: "rtp://239.254.19.(1-255):7000" },
    ],
  },
  {
    label: "西藏",
    sources: [{ label: "西藏电信 · 组播", value: "rtp://239.105.0.(7-140):5140" }],
  },
  {
    label: "陕西",
    sources: [
      {
        label: "陕西移动 · 单播 PLTV",
        value:
          "http://dbiptv.sn.chinamobile.com/PLTV/8888889(0-3)/224/322122(5785-7140)/index.m3u8",
      },
    ],
  },
  {
    label: "甘肃",
    sources: [
      { label: "甘肃联通 · 组播", value: "rtp://239.255.36.(4-154):8231" },
      { label: "甘肃电信 · 组播", value: "rtp://239.255.(29-30).(2-254):8231" },
    ],
  },
  {
    label: "新疆",
    sources: [{ label: "新疆电信 · 组播", value: "rtp://238.125.(0-7).(1-254):5140" }],
  },
];

const phaseText: Record<string, string> = {
  validate: "校验直播源",
  capture: "抓取画面",
  recognize: "识别频道名",
  done: "已完成",
  stopped: "已停止",
  error: "出错",
};

const percent = computed(() => {
  const p = progress.value;
  if (!p || p.total === 0) return 0;
  return Math.min(100, Math.round((p.done / p.total) * 100));
});

const validCount = computed(
  () => Object.values(itemMap).filter((i) => i.status === "valid").length,
);
const recognizedCount = computed(
  () => Object.values(itemMap).filter((i) => i.recognized).length,
);
const unrecognizedCount = computed(
  () =>
    Object.values(itemMap).filter(
      (i) => i.status === "valid" && !i.recognized && !i.manual_name,
    ).length,
);
const correctedCount = computed(
  () => Object.values(itemMap).filter((i) => i.corrected).length,
);

const list = computed(() => {
  const q = query.value.trim().toLowerCase();
  return Object.values(itemMap)
    .filter((it) => {
      if (filter.value === "valid" && it.status !== "valid") return false;
      if (filter.value === "recognized" && !it.recognized) return false;
      if (
        filter.value === "unrecognized" &&
        !(it.status === "valid" && !it.recognized && !it.manual_name)
      )
        return false;
      if (filter.value === "corrected" && !it.corrected) return false;
      if (qualityFilter.value.length && !qualityFilter.value.includes(it.quality))
        return false;
      if (!q) return true;
      return (
        it.name.toLowerCase().includes(q) ||
        (it.manual_name ?? "").toLowerCase().includes(q) ||
        it.url.toLowerCase().includes(q) ||
        (it.recognized ?? "").toLowerCase().includes(q)
      );
    })
    .sort((a, b) => a.id - b.id);
});

const selected = ref<number[]>([]);
const recogRunning = ref(false);
const editingId = ref<number | null>(null);
const editName = ref("");

const selectedCount = computed(() => selected.value.length);
const allSelected = computed(
  () => list.value.length > 0 && list.value.every((it) => selected.value.includes(it.id)),
);

function isSelected(id: number) {
  return selected.value.includes(id);
}

function toggleSelect(id: number) {
  const i = selected.value.indexOf(id);
  if (i >= 0) selected.value.splice(i, 1);
  else selected.value.push(id);
}

function toggleAll() {
  if (allSelected.value) {
    const visible = new Set(list.value.map((it) => it.id));
    selected.value = selected.value.filter((id) => !visible.has(id));
  } else {
    selected.value = [...new Set([...selected.value, ...list.value.map((it) => it.id)])];
  }
}

function displayName(it: ScanItem): string {
  return it.manual_name || it.name || "未命名频道";
}

function qualityLabel(q: string): string {
  return qualityOptions.find((o) => o.value === q)?.label ?? q;
}

function toggleQualityFilter(v: string) {
  const i = qualityFilter.value.indexOf(v);
  if (i >= 0) qualityFilter.value.splice(i, 1);
  else qualityFilter.value.push(v);
}

const exportQualityText = computed(() =>
  exportQualities.value.length
    ? exportQualities.value.map((v) => qualityLabel(v)).join("+")
    : "全部",
);

function showToast(msg: string) {
  toast.value = msg;
  if (toastTimer) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => (toast.value = ""), 3200);
}

async function refreshEnv() {
  try {
    env.value = await api.getEnvInfo();
  } catch (e) {
    showToast(String(e));
  }
}

async function updateEstimate() {
  const list = expressions.value.map((s) => s.trim()).filter(Boolean);
  if (!list.length) {
    estimate.value = 0;
    return;
  }
  try {
    const counts = await Promise.all(
      list.map((e) => api.estimateExpression(e).catch(() => 0)),
    );
    estimate.value = counts.reduce((a, b) => a + b, 0);
  } catch {
    estimate.value = 0;
  }
}

function addExpression() {
  expressions.value.push("");
}

function removeExpression(i: number) {
  if (expressions.value.length <= 1) {
    expressions.value = [""];
    return;
  }
  expressions.value.splice(i, 1);
}

function applyPreset(v: string) {
  if (!v) return;
  const empty = expressions.value.findIndex((s) => !s.trim());
  if (empty >= 0) expressions.value[empty] = v;
  else expressions.value.push(v);
}

const provinceIndex = ref<number | null>(null);
const sourceIndex = ref<number | null>(null);
const segmentValue = ref("");

const activeProvince = computed<ProvincePreset | null>(() => {
  if (provinceIndex.value === null) return null;
  return presets[provinceIndex.value] ?? null;
});

const activeSource = computed<PresetSource | null>(() => {
  const p = activeProvince.value;
  if (!p || sourceIndex.value === null) return null;
  return p.sources[sourceIndex.value] ?? null;
});

function onProvinceChange(e: Event) {
  const raw = (e.target as HTMLSelectElement).value;
  provinceIndex.value = raw === "" ? null : Number(raw);
  sourceIndex.value = null;
  segmentValue.value = "";
}

function onSourceChange(e: Event) {
  const raw = (e.target as HTMLSelectElement).value;
  sourceIndex.value = raw === "" ? null : Number(raw);
  segmentValue.value = "";
  const s = activeSource.value;
  if (s && s.value) applyPreset(s.value);
}

function onSegmentChange(e: Event) {
  const v = (e.target as HTMLSelectElement).value;
  segmentValue.value = v;
  if (v) applyPreset(v);
}

watch(expressions, () => updateEstimate(), { deep: true });

function addPlaylistSource() {
  playlistSources.value.push("");
}

function removePlaylistSource(i: number) {
  if (playlistSources.value.length <= 1) {
    playlistSources.value = [""];
  } else {
    playlistSources.value.splice(i, 1);
  }
  playlistTotal.value = 0;
  playlistSample.value = [];
}

async function pickPlaylist(i: number) {
  const f = await open({
    multiple: false,
    filters: [{ name: "播放列表", extensions: ["m3u", "m3u8", "txt", "pls"] }],
  });
  if (typeof f === "string") {
    playlistSources.value[i] = f;
    await loadPreview();
  }
}

async function loadPreview() {
  const sources = playlistSources.value.map((s) => s.trim()).filter(Boolean);
  if (!sources.length) return;
  let total = 0;
  const sample: { name: string; url: string }[] = [];
  const errors: string[] = [];
  for (const src of sources) {
    try {
      const p = await api.previewPlaylist(src);
      total += p.total;
      for (const s of p.sample) {
        if (sample.length < 6) sample.push({ name: s.name, url: s.url });
      }
    } catch (e) {
      errors.push(String(e));
    }
  }
  playlistTotal.value = total;
  playlistSample.value = sample;
  if (errors.length) showToast(errors[0]);
  else showToast(`已解析 ${total} 个频道（${sources.length} 个列表）`);
}

async function start() {
  if (running.value || recogRunning.value) return;
  const exprs = expressions.value.map((s) => s.trim()).filter(Boolean);
  const sources = playlistSources.value.map((s) => s.trim()).filter(Boolean);
  if (mode.value === "blind" && exprs.length === 0) {
    showToast("请填写至少一个盲扫表达式");
    return;
  }
  if (mode.value === "playlist" && sources.length === 0) {
    showToast("请添加至少一个播放列表（本地文件或在线地址）");
    return;
  }
  const req = {
    mode: mode.value,
    expressions: exprs,
    playlist_sources: sources,
    concurrency: concurrency.value,
    timeout_ms: timeoutMs.value,
    max_urls: maxUrls.value,
    auto_capture: autoCapture.value,
    auto_recognize: autoRecognize.value,
    use_ocr: useOcr.value,
  };
  Object.keys(itemMap).forEach((k) => delete itemMap[Number(k)]);
  selected.value = [];
  progress.value = {
    phase: "validate",
    total: mode.value === "blind" ? estimate.value : playlistTotal.value,
    done: 0,
    valid: 0,
    invalid: 0,
    message: "正在启动…",
  };
  try {
    await api.startScan(req);
    running.value = true;
  } catch (e) {
    showToast(String(e));
  }
}

async function stop() {
  await api.stopScan();
  showToast("正在停止…");
}

async function recognizeTargets(ids: number[]) {
  if (!ids.length || recogRunning.value || running.value) return;
  recogRunning.value = true;
  progress.value = {
    phase: "recognize",
    total: ids.length,
    done: 0,
    valid: 0,
    invalid: 0,
    message: "正在准备重新识别…",
  };
  try {
    await api.recognizeItems([...ids], true, useOcr.value);
    showToast(`已开始重抓帧识别 ${ids.length} 个频道`);
  } catch (e) {
    recogRunning.value = false;
    showToast(String(e));
  }
}

function startEdit(it: ScanItem) {
  editingId.value = it.id;
  editName.value = it.manual_name || it.name;
}

function cancelEdit() {
  editingId.value = null;
  editName.value = "";
}

async function applyRename(id: number, value: string) {
  const updated = await api.renameItem(id, value);
  itemMap[updated.id] = updated;
  return updated;
}

async function saveEdit(it: ScanItem) {
  try {
    await applyRename(it.id, editName.value);
    showToast(editName.value.trim() ? "频道名已更新" : "已恢复原频道名");
    cancelEdit();
  } catch (e) {
    showToast(String(e));
  }
}

async function exportM3u() {
  const path = await save({
    defaultPath: "iptv_checked.m3u",
    filters: [{ name: "M3U", extensions: ["m3u"] }],
  });
  if (typeof path === "string") {
    try {
      const n = await api.exportPlaylist(
        path,
        true,
        !preferOriginal.value,
        exportQualities.value,
      );
      const modeText = preferOriginal.value ? "保留原名" : "优先识别名";
      const qText = exportQualities.value.length
        ? ` · 清晰度 ${exportQualityText.value}`
        : "";
      showToast(`已导出 ${n} 条（${modeText}${qText}）到 ${path}`);
    } catch (e) {
      showToast(String(e));
    }
  }
}

function thumb(it: ScanItem): string {
  return it.screenshot ? convertFileSrc(it.screenshot) : "";
}

function statusText(s: string): string {
  if (s === "valid") return "有效";
  if (s === "invalid") return "无效";
  if (s === "checking") return "校验中";
  return "待处理";
}

function copyUrl(url: string) {
  navigator.clipboard.writeText(url).then(
    () => showToast("已复制地址"),
    () => showToast("复制失败"),
  );
}

function openPreview(it: ScanItem) {
  if (it.screenshot) preview.value = it;
}

const previewIndex = computed(() =>
  preview.value ? list.value.findIndex((it) => it.id === preview.value!.id) : -1,
);
const canPrev = computed(() => previewIndex.value > 0);
const canNext = computed(
  () => previewIndex.value >= 0 && previewIndex.value < list.value.length - 1,
);

function stepPreview(delta: number) {
  if (!preview.value) return;
  const target = list.value[previewIndex.value + delta];
  if (target) {
    cancelPreviewEdit();
    preview.value = target;
  }
}

async function closePreview() {
  const id = preview.value?.id;
  cancelPreviewEdit();
  preview.value = null;
  if (id == null) return;
  await nextTick();
  document
    .querySelector(`.row[data-id="${id}"]`)
    ?.scrollIntoView({ block: "center", behavior: "smooth" });
}

const previewEditing = ref(false);
const previewDraft = ref("");
const previewInput = ref<HTMLInputElement | null>(null);

function startPreviewEdit() {
  if (!preview.value) return;
  previewDraft.value = preview.value.manual_name || preview.value.name;
  previewEditing.value = true;
  nextTick(() => previewInput.value?.focus());
}

function cancelPreviewEdit() {
  previewEditing.value = false;
  previewDraft.value = "";
}

async function savePreviewEdit() {
  if (!preview.value) return;
  try {
    preview.value = await applyRename(preview.value.id, previewDraft.value);
    showToast(previewDraft.value.trim() ? "频道名已更新" : "已恢复原频道名");
    cancelPreviewEdit();
  } catch (e) {
    showToast(String(e));
  }
}

const castOpen = ref(false);
const castItem = ref<ScanItem | null>(null);
const castMode = ref<"direct" | "relay">("direct");
const castDevices = ref<DlnaDevice[]>([]);
const castLoading = ref(false);
const castPushing = ref("");
const castError = ref("");
const castPlayUrl = ref("");

function openCast(it: ScanItem) {
  castItem.value = it;
  castOpen.value = true;
  castDevices.value = [];
  castError.value = "";
  castPlayUrl.value = "";
  void discoverCast();
}

function closeCast() {
  if (castPushing.value) return;
  castOpen.value = false;
  castItem.value = null;
  castDevices.value = [];
}

async function discoverCast() {
  if (castLoading.value) return;
  castLoading.value = true;
  castError.value = "";
  castDevices.value = [];
  try {
    castDevices.value = await api.dlnaDiscover(2500);
    if (!castDevices.value.length) {
      castError.value = "未发现 DLNA 设备，请确认电视与本机在同一局域网并已开启投屏";
    }
  } catch (e) {
    castError.value = String(e);
  } finally {
    castLoading.value = false;
  }
}

async function pushTo(device: DlnaDevice) {
  if (!castItem.value || castPushing.value) return;
  castPushing.value = device.location;
  castError.value = "";
  castPlayUrl.value = "";
  try {
    const r = await api.dlnaPush(
      castItem.value.url,
      castMode.value,
      device,
      displayName(castItem.value),
    );
    castPlayUrl.value = r.play_url;
    showToast(`已推送到 ${device.name}`);
    if (castLogOpen.value) await refreshCastLog();
  } catch (e) {
    castError.value = String(e);
  } finally {
    castPushing.value = "";
  }
}

const castLogOpen = ref(false);
const castLog = ref<CastEntry[]>([]);
const castServer = ref<CastServerInfo | null>(null);
const castLogLoading = ref(false);

async function refreshCastLog() {
  castLogLoading.value = true;
  try {
    const [items, info] = await Promise.all([api.castLog(), api.castServerInfo()]);
    castLog.value = items;
    castServer.value = info;
  } catch (e) {
    showToast(String(e));
  } finally {
    castLogLoading.value = false;
  }
}

async function openCastLog() {
  castLogOpen.value = true;
  await refreshCastLog();
}

// 手机随时可能投屏，面板打开期间定时刷新，做到实时看到新地址
let castTimer: number | undefined;
watch(castLogOpen, (open) => {
  if (castTimer) {
    clearInterval(castTimer);
    castTimer = undefined;
  }
  if (open) {
    castTimer = window.setInterval(() => void refreshCastLog(), 2500);
  }
});

async function clearCastLog() {
  try {
    await api.castClear();
    castLog.value = [];
    showToast("已清空投屏记录");
  } catch (e) {
    showToast(String(e));
  }
}

async function saveCastLog() {
  if (!castLog.value.length) {
    showToast("暂无投屏记录");
    return;
  }
  try {
    const path = await save({
      defaultPath: "iptv-cast.m3u",
      filters: [{ name: "M3U", extensions: ["m3u", "m3u8"] }],
    });
    if (!path) return;
    const n = await api.castExport(path);
    showToast(`已保存 ${n} 条投屏记录到 ${path}`);
  } catch (e) {
    showToast(String(e));
  }
}

async function copyPlaylistUrl() {
  const url = castServer.value?.playlist_url;
  if (!url) return;
  try {
    await navigator.clipboard.writeText(url);
    showToast("已复制播放列表地址");
  } catch {
    showToast("复制失败，请手动选中复制");
  }
}

function castTime(ts: number) {
  const d = new Date(ts * 1000);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function onKey(e: KeyboardEvent) {
  if (e.key !== "Escape") return;
  if (castLogOpen.value) {
    castLogOpen.value = false;
    return;
  }
  if (castOpen.value) {
    closeCast();
    return;
  }
  preview.value = null;
}

onMounted(async () => {
  try {
    const width = Math.min(window.screen.availWidth - 16, 1440);
    const height = Math.min(window.screen.availHeight - 48, 900);
    if (width >= 700 && height >= 480) {
      const win = getCurrentWindow();
      await win.setSize(new LogicalSize(width, height));
      await win.center();
    }
  } catch {
    // 窗口尺寸调整失败时保持配置默认值
  }
  await refreshEnv();
  await updateEstimate();
  const un1 = await listen<ScanItem>("scan-item", (e) => {
    itemMap[e.payload.id] = e.payload;
  });
  const un2 = await listen<Progress>("scan-progress", async (e) => {
    progress.value = e.payload;
    if (e.payload.phase === "done" || e.payload.phase === "stopped") {
      const wasRecognizing = recogRunning.value;
      running.value = false;
      recogRunning.value = false;
      if (wasRecognizing) {
        // 重新识别会改变频道的识别状态与分类，清空选择并同步最新结果，
        // 避免工具条按钮上的选中数量与列表脱节
        selected.value = [];
        try {
          const latest = await api.getResults();
          latest.forEach((it) => (itemMap[it.id] = it));
        } catch {
          /* 同步失败时保留现有列表 */
        }
      }
      refreshEnv();
    }
  });
  unlisteners.push(un1, un2);
  window.addEventListener("keydown", onKey);
  try {
    const old = await api.getResults();
    if (old.length) old.forEach((it) => (itemMap[it.id] = it));
  } catch {
    /* ignore */
  }
});

onUnmounted(() => {
  unlisteners.forEach((u) => u());
  window.removeEventListener("keydown", onKey);
  if (castTimer) clearInterval(castTimer);
});
</script>

<template>
  <div class="app">
    <header class="topbar">
      <div class="brand">
        <div class="logo">
          <svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.8">
            <rect x="2.5" y="4" width="19" height="13" rx="2.5" />
            <path d="M8 21h8M12 17v4" stroke-linecap="round" />
            <path d="M7 9.5l3 2.5-3 2.5" stroke-linecap="round" stroke-linejoin="round" />
          </svg>
        </div>
        <div>
          <h1>IPTV 直播源检验与盲扫</h1>
          <p>盲扫 · 有效性校验 · 台标识别 · 频道纠错 · 自动截图</p>
        </div>
      </div>
      <div class="chips">
        <span class="chip" :class="env?.ffmpeg ? 'ok' : 'err'">
          FFmpeg {{ env?.ffmpeg ? "就绪" : "缺失" }}
        </span>
        <span class="chip" :class="env?.model_ready ? 'ok' : 'err'">
          模型 {{ env?.model_classes ?? 0 }} 类
        </span>
        <span class="chip" :class="env?.ocr_ready ? 'ok' : 'warn'">OCR {{ env?.ocr_ready ? "就绪" : "缺失" }}</span>
        <span class="chip" :class="env?.ort_ready ? 'ok' : 'err'">ONNX Runtime</span>
        <button class="ghost" @click="refreshEnv">刷新</button>
      </div>
    </header>

    <main class="layout">
      <section class="panel">
        <div class="tabs">
          <button :class="{ active: mode === 'blind' }" @click="mode = 'blind'">盲扫</button>
          <button :class="{ active: mode === 'playlist' }" @click="mode = 'playlist'">导入播放列表</button>
        </div>

        <div v-if="mode === 'blind'" class="form">
          <div class="field">
            <span>盲扫表达式（可添加多个，展开后合并；支持 (1-999) 与 (0-f) 十六进制，多段区间做笛卡尔积）</span>
            <div v-for="(_, i) in expressions" :key="i" class="src-row">
              <input
                v-model="expressions[i]"
                spellcheck="false"
                placeholder="http://host/path/(1-999)/index.m3u8"
              />
              <button
                class="ghost tiny"
                :disabled="expressions.length <= 1"
                @click="removeExpression(i)"
              >
                删除
              </button>
            </div>
            <div class="src-actions">
              <button class="ghost tiny" @click="addExpression">+ 添加表达式</button>
            </div>
          </div>
          <div class="preset-row">
            <select
              :value="provinceIndex === null ? '' : String(provinceIndex)"
              @change="onProvinceChange"
            >
              <option value="">选择省份…</option>
              <option v-for="(p, i) in presets" :key="p.label" :value="String(i)">{{ p.label }}</option>
            </select>
            <select
              :value="sourceIndex === null ? '' : String(sourceIndex)"
              :disabled="!activeProvince"
              @change="onSourceChange"
            >
              <option value="">
                {{ activeProvince ? `选择运营商 / 来源（共 ${activeProvince.sources.length} 项）…` : "先选省份…" }}
              </option>
              <option
                v-for="(s, i) in activeProvince ? activeProvince.sources : []"
                :key="s.label"
                :value="String(i)"
              >
                {{ s.label }}
              </option>
            </select>
            <select
              v-if="activeSource && activeSource.segments"
              :value="segmentValue"
              @change="onSegmentChange"
            >
              <option value="">选择具体段位（共 {{ activeSource.segments.length }} 段）…</option>
              <option v-for="s in activeSource.segments" :key="s.value" :value="s.value">{{ s.label }}</option>
            </select>
            <span class="hint">预计 {{ estimate.toLocaleString() }} 个地址</span>
          </div>
        </div>

        <div v-else class="form">
          <div class="field">
            <span>播放列表（本地文件或在线地址，可添加多个）</span>
            <div v-for="(_, i) in playlistSources" :key="i" class="src-row">
              <input
                v-model="playlistSources[i]"
                placeholder="m3u/txt/pls 本地路径，或 http(s) 在线列表地址"
              />
              <button class="ghost tiny" @click="pickPlaylist(i)">选择文件</button>
              <button
                class="ghost tiny"
                :disabled="playlistSources.length <= 1"
                @click="removePlaylistSource(i)"
              >
                删除
              </button>
            </div>
            <div class="src-actions">
              <button class="ghost tiny" @click="addPlaylistSource">+ 添加列表</button>
              <button class="ghost tiny" @click="loadPreview">解析全部</button>
            </div>
          </div>
          <div v-if="playlistTotal" class="preview-box">
            <p class="hint">
              共 {{ playlistTotal }} 个频道（{{ playlistSourceCount }} 个列表，仅显示前 6 条）
            </p>
            <ul>
              <li v-for="(s, i) in playlistSample" :key="i">
                <span>{{ s.name }}</span>
                <code>{{ s.url }}</code>
              </li>
            </ul>
          </div>
        </div>

        <div class="options">
          <label class="mini">
            <span>并发</span>
            <input v-model.number="concurrency" type="number" min="1" max="256" />
          </label>
          <label class="mini">
            <span>超时 ms</span>
            <input v-model.number="timeoutMs" type="number" min="500" max="60000" step="500" />
          </label>
          <label class="mini">
            <span>最大数量</span>
            <input v-model.number="maxUrls" type="number" min="1" max="200000" step="1000" />
          </label>
        </div>

        <div class="toggles">
          <label class="switch"><input v-model="autoCapture" type="checkbox" /><span>自动截图</span></label>
          <label class="switch"><input v-model="autoRecognize" type="checkbox" /><span>模型识别频道名</span></label>
          <label class="switch"><input v-model="useOcr" type="checkbox" /><span>OCR 辅助</span></label>
        </div>

        <div class="actions">
          <button class="primary" :disabled="running || recogRunning" @click="start">
            {{ running ? "任务进行中…" : recogRunning ? "重新识别中…" : "开始任务" }}
          </button>
          <button v-if="running || recogRunning" class="danger" @click="stop">停止</button>
        </div>

        <div v-if="progress" class="progress-card">
          <div class="progress-head">
            <strong>{{ phaseText[progress.phase] ?? progress.phase }}</strong>
            <span>{{ progress.message }}</span>
          </div>
          <div class="bar"><i :style="{ width: percent + '%' }" /></div>
          <div class="stats">
            <span>进度 {{ progress.done.toLocaleString() }} / {{ progress.total.toLocaleString() }}</span>
            <template v-if="progress.phase !== 'recognize'">
              <span class="ok-text">有效 {{ progress.valid }}</span>
              <span class="muted">无效 {{ progress.invalid }}</span>
            </template>
          </div>
        </div>
      </section>

      <section class="results">
        <div class="toolbar">
          <div class="filters">
            <button :class="{ active: filter === 'valid' }" @click="filter = 'valid'">有效 {{ validCount }}</button>
            <button :class="{ active: filter === 'recognized' }" @click="filter = 'recognized'">
              已识别 {{ recognizedCount }}
            </button>
            <button :class="{ active: filter === 'unrecognized' }" @click="filter = 'unrecognized'">
              未识别 {{ unrecognizedCount }}
            </button>
            <button :class="{ active: filter === 'corrected' }" @click="filter = 'corrected'">
              待纠错 {{ correctedCount }}
            </button>
            <button :class="{ active: filter === 'all' }" @click="filter = 'all'">全部</button>
            <span class="filter-sep"></span>
            <button
              v-for="q in qualityOptions"
              :key="q.value"
              class="quality-chip"
              :class="{ active: qualityFilter.includes(q.value) }"
              title="按清晰度筛选（可多选）"
              @click="toggleQualityFilter(q.value)"
            >
              {{ q.label }}
            </button>
          </div>
          <div class="tool-right">
            <label class="select-all" title="全选当前列表">
              <input type="checkbox" :checked="allSelected" @change="toggleAll" />
              <span>全选</span>
            </label>
            <button
              class="ghost"
              :disabled="!selectedCount || recogRunning || running"
              @click="recognizeTargets(selected)"
            >
              重抓帧识别{{ selectedCount ? ` (${selectedCount})` : "" }}
            </button>
            <input v-model="query" class="search" placeholder="搜索频道名 / 地址" />
            <label
              class="select-all"
              title="勾选后导出优先使用播放列表原名；盲扫条目仍使用识别名，手动改名始终优先"
            >
              <input v-model="preferOriginal" type="checkbox" />
              <span>保留原名</span>
            </label>
            <details class="quality-pick">
              <summary>清晰度：{{ exportQualityText }}</summary>
              <div class="quality-menu">
                <label v-for="q in qualityOptions" :key="q.value">
                  <input v-model="exportQualities" type="checkbox" :value="q.value" />
                  <span>{{ q.label }}</span>
                </label>
              </div>
            </details>
            <button class="ghost" @click="exportM3u">导出 M3U</button>
            <button class="ghost" @click="openCastLog">
              投屏记录<span v-if="castLog.length">（{{ castLog.length }}）</span>
            </button>
          </div>
        </div>

        <div v-if="list.length === 0" class="empty">
          <div class="empty-grid">
            <div class="empty-card" @click="mode = 'blind'">
              <div class="ico">B</div>
              <h3>盲扫</h3>
              <p>按运营商地址表达式批量生成并校验直播源，适合寻找可用单播/组播地址。</p>
            </div>
            <div class="empty-card" @click="mode = 'playlist'">
              <div class="ico">M</div>
              <h3>导入播放列表</h3>
              <p>解析 m3u / txt / pls，逐条校验，并用台标模型纠正错误频道名。</p>
            </div>
          </div>
          <p class="empty-tip">结果会实时出现在这里，自动显示截图画面对照台标。</p>
        </div>

        <div v-else class="rows">
          <div v-for="it in list" :key="it.id" class="row" :data-id="it.id">
            <label class="pick" title="选择该频道">
              <input type="checkbox" :checked="isSelected(it.id)" @change="toggleSelect(it.id)" />
            </label>
            <div class="thumb" :class="{ empty: !it.screenshot }" @click="openPreview(it)">
              <img v-if="it.screenshot" :src="thumb(it)" alt="" loading="lazy" />
              <span v-else>{{ it.frames.length ? "无画面" : "待抓帧" }}</span>
            </div>
            <div class="info">
              <div class="headline">
                <div v-if="editingId === it.id" class="name-edit">
                  <input
                    v-model="editName"
                    placeholder="输入频道名，留空恢复原名称"
                    @keydown.enter="saveEdit(it)"
                    @keydown.esc="cancelEdit"
                  />
                  <button class="ghost tiny" @click="saveEdit(it)">保存</button>
                  <button class="ghost tiny" @click="cancelEdit">取消</button>
                </div>
                <template v-else>
                  <button
                    class="name"
                    :title="`${displayName(it)}（点击改名）`"
                    @click="startEdit(it)"
                  >
                    {{ displayName(it) }}
                  </button>
                  <span v-if="it.manual_name" class="manual-tag">手动</span>
                </template>
                <span
                  v-if="it.quality"
                  class="quality"
                  :class="`q-${it.quality.toLowerCase()}`"
                >{{ qualityLabel(it.quality) }}</span>
                <span class="state" :class="it.status">{{ statusText(it.status) }}</span>
                <span v-if="it.latency_ms" class="latency">{{ it.latency_ms }} ms</span>
              </div>
              <div class="url" :title="it.url">{{ it.url }}</div>
              <div class="sub">
                <span v-if="it.recognized" class="rec">
                  <i class="dot" />{{ it.recognized }}<em>{{ Math.round(it.confidence * 100) }}%</em>
                </span>
                <span v-else class="muted">{{
                  it.status === "invalid" ? it.reason || "无效" : it.note || "未识别"
                }}</span>
                <span v-if="it.corrected" class="correct">建议改为 "{{ it.corrected }}"</span>
              </div>
            </div>
            <div class="ops">
              <button class="ghost tiny" @click="copyUrl(it.url)">复制地址</button>
              <button
                class="ghost tiny"
                :disabled="recogRunning || running"
                @click="recognizeTargets([it.id])"
              >
                重抓帧识别
              </button>
              <button class="ghost tiny" @click="startEdit(it)">改名</button>
              <button
                class="ghost tiny"
                :disabled="it.status !== 'valid'"
                @click="openCast(it)"
              >推流到 TV</button>
            </div>
          </div>
        </div>
      </section>
    </main>

    <div v-if="preview" class="lightbox" @click.self="closePreview">
      <div class="lightbox-inner">
        <img v-if="preview.screenshot" :src="convertFileSrc(preview.screenshot!)" alt="" />
        <div v-else class="lightbox-empty">该频道暂无抓帧</div>
        <div class="lightbox-bar">
          <div v-if="previewEditing" class="name-edit">
            <input
              ref="previewInput"
              v-model="previewDraft"
              placeholder="输入频道名，留空恢复原名称"
              @keydown.enter="savePreviewEdit"
              @keydown.esc="cancelPreviewEdit"
            />
            <button class="ghost tiny" @click="savePreviewEdit">保存</button>
            <button class="ghost tiny" @click="cancelPreviewEdit">取消</button>
          </div>
          <div v-else>
            <strong>{{ displayName(preview) }}</strong>
            <span v-if="preview.recognized" class="muted"> · {{ Math.round(preview.confidence * 100) }}%</span>
          </div>
          <code>{{ preview.url }}</code>
          <button v-if="!previewEditing" class="ghost" @click="startPreviewEdit">改名</button>
          <button class="ghost" @click="closePreview">关闭</button>
        </div>
        <div class="lightbox-nav">
          <button class="ghost" :disabled="!canPrev" @click="stepPreview(-1)">← 上一频道</button>
          <span class="lightbox-pos">{{ previewIndex + 1 }} / {{ list.length }}</span>
          <button class="ghost" :disabled="!canNext" @click="stepPreview(1)">下一频道 →</button>
        </div>
      </div>
    </div>

    <div v-if="castOpen" class="cast-mask" @click.self="closeCast">
      <div class="cast-panel">
        <header class="cast-head">
          <strong>推流到电视</strong>
          <button class="ghost tiny" @click="closeCast">关闭</button>
        </header>
        <div v-if="castItem" class="cast-target">
          <div class="cast-target-name">{{ displayName(castItem) }}</div>
          <code :title="castItem.url">{{ castItem.url }}</code>
        </div>
        <div class="cast-modes">
          <button
            class="cast-mode"
            :class="{ active: castMode === 'direct' }"
            @click="castMode = 'direct'"
          >
            <b>直推模式</b>
            <span>把源地址原样交给电视，本机不转发；要求电视能直接访问该地址</span>
          </button>
          <button
            class="cast-mode"
            :class="{ active: castMode === 'relay' }"
            @click="castMode = 'relay'"
          >
            <b>中转模式</b>
            <span>由本机代理转发并补齐 UA、改写 HLS 切片；电视只需能访问本机</span>
          </button>
        </div>
        <div class="cast-devices">
          <div class="cast-devices-head">
            <span>电视设备{{ castDevices.length ? `（${castDevices.length}）` : "" }}</span>
            <button class="ghost tiny" :disabled="castLoading" @click="discoverCast">
              {{ castLoading ? "搜索中…" : "重新搜索" }}
            </button>
          </div>
          <div v-if="castLoading" class="cast-tip">正在搜索局域网内的 DLNA 设备…</div>
          <div v-else-if="!castDevices.length" class="cast-tip">
            {{ castError || "未发现设备" }}
          </div>
          <button
            v-for="d in castDevices"
            :key="d.location"
            class="cast-device"
            :disabled="!!castPushing"
            @click="pushTo(d)"
          >
            <span class="cast-device-name">{{ d.name }}</span>
            <span class="cast-device-ip">{{ d.ip }}</span>
            <span class="cast-device-state">{{ castPushing === d.location ? "推送中…" : "推送" }}</span>
          </button>
          <div v-if="castError && castDevices.length" class="cast-tip err">{{ castError }}</div>
          <div v-if="castPlayUrl" class="cast-tip ok">
            已推送：<code>{{ castPlayUrl }}</code>
          </div>
        </div>
      </div>
    </div>

    <div v-if="castLogOpen" class="cast-mask" @click.self="castLogOpen = false">
      <div class="cast-panel">
        <header class="cast-head">
          <strong>投屏记录 · DLNA 接收</strong>
          <button class="ghost tiny" @click="castLogOpen = false">关闭</button>
        </header>
        <div class="cast-target">
          <div class="cast-target-name">
            接收投屏 · {{ castServer?.renderer_name || "IPTV Scan Studio 投屏接收" }}
          </div>
          <div
            class="cast-tip"
            :class="castServer?.renderer_ready ? 'ok' : 'err'"
          >
            {{
              castServer?.renderer_ready
                ? "已在局域网广播：手机视频的「投屏 / 无线显示」里选择该设备，地址会自动记录到下方"
                : "SSDP 未监听（1900 端口可能被占用），手机可能搜不到本机"
            }}
          </div>
        </div>
        <div class="cast-target">
          <div class="cast-target-name">播放列表地址（电视/播放器可直接订阅）</div>
          <div class="cast-url-row">
            <code>{{ castServer?.playlist_url || "服务启动中…" }}</code>
            <button class="ghost tiny" :disabled="!castServer" @click="copyPlaylistUrl">复制</button>
          </div>
        </div>
        <details class="cast-diag">
          <summary>发现诊断（最近 M-SEARCH / HTTP / SOAP 请求）</summary>
          <div v-if="!castServer?.diagnostics?.length" class="cast-tip">
            暂无请求；在手机上点「投屏」后这里会显示对方发来的协议细节
          </div>
          <div
            v-for="(d, i) in castServer?.diagnostics || []"
            :key="`${d.at}-${i}`"
            class="cast-diag-line"
          >
            <span>{{ castTime(d.at) }}</span>
            <span class="cast-diag-kind">{{ d.kind }}</span>
            <code>{{ d.detail }}</code>
          </div>
        </details>
        <div class="cast-devices">

          <div class="cast-devices-head">
            <span>已记录 {{ castLog.length }} 条</span>
            <div class="cast-head-actions">
              <button class="ghost tiny" :disabled="castLogLoading" @click="refreshCastLog">刷新</button>
              <button class="ghost tiny" :disabled="!castLog.length" @click="clearCastLog">清空</button>
            </div>
          </div>
          <div v-if="!castLog.length" class="cast-tip">
            还没有记录：手机把视频投到本设备后，投屏地址会自动出现在这里
          </div>
          <div v-for="e in castLog" :key="e.id" class="cast-row">
            <div class="cast-row-main">
              <span class="cast-row-name">{{ e.name }}</span>
              <span class="cast-row-meta">
                被投屏 · {{ e.device }} · {{ castTime(e.created_at) }}
              </span>
            </div>
            <code class="cast-row-url" :title="e.play_url">{{ e.play_url }}</code>
          </div>
        </div>
        <div class="cast-foot">
          <button class="ghost" :disabled="!castLog.length" @click="saveCastLog">保存为 M3U</button>
        </div>
      </div>
    </div>

    <div v-if="toast" class="toast">{{ toast }}</div>
  </div>
</template>

<style scoped>
.app {
  height: 100%;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
.topbar {
  display: flex;
  flex-wrap: wrap;
  row-gap: 8px;
  align-items: center;
  justify-content: space-between;
  padding: 16px 22px;
  border-bottom: 1px solid var(--line);
  background: rgba(11, 15, 23, 0.75);
  backdrop-filter: blur(12px);
}
.brand {
  display: flex;
  gap: 12px;
  align-items: center;
}
.brand h1 {
  margin: 0;
  font-size: 17px;
  letter-spacing: 0.2px;
}
.brand p {
  margin: 3px 0 0;
  color: var(--muted);
  font-size: 12px;
}
.logo {
  width: 40px;
  height: 40px;
  display: grid;
  place-items: center;
  border-radius: 12px;
  color: #cfe0ff;
  background: linear-gradient(135deg, rgba(79, 140, 255, 0.3), rgba(124, 92, 255, 0.25));
  border: 1px solid rgba(79, 140, 255, 0.35);
}
.chips {
  display: flex;
  gap: 8px;
  align-items: center;
  flex-wrap: wrap;
  justify-content: flex-end;
}
.chip {
  font-size: 12px;
  padding: 5px 10px;
  border-radius: 999px;
  border: 1px solid var(--line);
  color: var(--muted);
  background: var(--panel);
}
.chip.ok {
  color: #a9f0cd;
  border-color: rgba(53, 199, 138, 0.35);
  background: rgba(53, 199, 138, 0.08);
}
.chip.warn {
  color: #ffd591;
  border-color: rgba(255, 176, 32, 0.3);
  background: rgba(255, 176, 32, 0.08);
}
.chip.err {
  color: #ffb5bd;
  border-color: rgba(255, 93, 108, 0.35);
  background: rgba(255, 93, 108, 0.08);
}
.layout {
  flex: 1;
  display: grid;
  grid-template-columns: 400px 1fr;
  gap: 18px;
  padding: 18px 22px 22px;
  min-height: 0;
}
.panel {
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: var(--radius);
  padding: 16px;
  display: flex;
  flex-direction: column;
  gap: 14px;
  overflow: auto;
}
.tabs {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 6px;
  background: var(--panel-2);
  padding: 5px;
  border-radius: 12px;
}
.tabs button {
  border: 0;
  background: transparent;
  padding: 9px;
  border-radius: 9px;
  color: var(--muted);
  font-weight: 600;
}
.tabs button.active {
  background: linear-gradient(135deg, rgba(79, 140, 255, 0.25), rgba(124, 92, 255, 0.2));
  color: var(--text);
}
.form {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.field span {
  display: block;
  font-size: 12px;
  color: var(--muted);
  margin-bottom: 6px;
}
textarea,
input,
select {
  width: 100%;
  background: #0d1420;
  border: 1px solid var(--line);
  border-radius: 10px;
  padding: 10px 12px;
  outline: none;
  transition: border 0.15s ease;
}
textarea:focus,
input:focus,
select:focus {
  border-color: rgba(79, 140, 255, 0.6);
}
textarea {
  resize: vertical;
  font-family: ui-monospace, "Cascadia Code", Consolas, monospace;
  font-size: 12.5px;
  line-height: 1.6;
}
.row {
  display: flex;
  gap: 8px;
}
.row input {
  flex: 1;
}
.src-row {
  display: flex;
  gap: 8px;
  margin-bottom: 8px;
}
.src-row input {
  flex: 1;
  min-width: 0;
}
.src-row button {
  flex: none;
}
.src-actions {
  display: flex;
  gap: 8px;
  flex-wrap: wrap;
}
.preset-row {
  display: flex;
  gap: 10px;
  align-items: center;
  flex-wrap: wrap;
}
.preset-row select {
  flex: 1 1 160px;
  min-width: 0;
}
.hint {
  color: var(--muted);
  font-size: 12px;
  white-space: nowrap;
}
.preview-box {
  background: #0d1420;
  border: 1px solid var(--line);
  border-radius: 10px;
  padding: 10px 12px;
  max-height: 170px;
  overflow: auto;
}
.preview-box ul {
  list-style: none;
  margin: 8px 0 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.preview-box li {
  display: flex;
  flex-direction: column;
  gap: 2px;
  font-size: 12px;
}
.preview-box code {
  color: var(--muted);
  font-size: 11px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.options {
  display: grid;
  grid-template-columns: repeat(3, 1fr);
  gap: 8px;
}
.mini span {
  display: block;
  font-size: 11px;
  color: var(--muted);
  margin-bottom: 4px;
}
.mini input {
  padding: 8px 10px;
}
.toggles {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}
.switch {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  font-size: 12px;
  background: var(--panel-2);
  border: 1px solid var(--line);
  padding: 7px 10px;
  border-radius: 9px;
  color: var(--muted);
}
.switch input {
  width: auto;
  accent-color: var(--accent);
}
.actions {
  display: flex;
  gap: 10px;
}
.primary,
.danger,
.ghost {
  border-radius: 10px;
  border: 1px solid transparent;
  padding: 10px 16px;
  font-weight: 600;
  transition: filter 0.15s ease, border 0.15s ease;
}
.primary {
  flex: 1;
  background: linear-gradient(135deg, var(--accent), var(--accent-2));
  color: white;
  box-shadow: 0 8px 20px rgba(79, 140, 255, 0.25);
}
.primary:disabled {
  opacity: 0.6;
  cursor: default;
  box-shadow: none;
}
.danger {
  background: rgba(255, 93, 108, 0.15);
  border-color: rgba(255, 93, 108, 0.4);
  color: #ffb9c0;
}
.ghost {
  background: var(--panel-2);
  border-color: var(--line);
  color: var(--text);
}
.ghost:hover,
.primary:hover:enabled {
  filter: brightness(1.12);
}
.ghost.tiny {
  padding: 6px 10px;
  font-size: 12px;
}
.ghost:disabled {
  opacity: 0.45;
  cursor: default;
}
.progress-card {
  background: var(--panel-2);
  border: 1px solid var(--line);
  border-radius: 12px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.progress-head {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  font-size: 12px;
  color: var(--muted);
}
.progress-head strong {
  color: var(--text);
}
.bar {
  height: 8px;
  border-radius: 999px;
  background: #0d1420;
  overflow: hidden;
}
.bar i {
  display: block;
  height: 100%;
  background: linear-gradient(90deg, var(--accent), var(--accent-2));
  transition: width 0.25s ease;
}
.stats {
  display: flex;
  gap: 14px;
  font-size: 12px;
  color: var(--muted);
}
.ok-text {
  color: var(--ok);
}
.muted {
  color: var(--muted);
}
.results {
  display: flex;
  flex-direction: column;
  min-height: 0;
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: var(--radius);
  overflow: hidden;
}
.toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 14px;
  border-bottom: 1px solid var(--line);
  background: rgba(18, 24, 38, 0.6);
  flex-wrap: wrap;
}
.filters {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  background: var(--panel-2);
  padding: 4px;
  border-radius: 10px;
}
.filters button {
  border: 0;
  background: transparent;
  color: var(--muted);
  padding: 7px 11px;
  border-radius: 8px;
  font-size: 12px;
  font-weight: 600;
}
.filters button.active {
  background: rgba(79, 140, 255, 0.2);
  color: var(--text);
}
.tool-right {
  display: flex;
  gap: 8px;
  align-items: center;
  flex-wrap: wrap;
}
.select-all {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--muted);
  white-space: nowrap;
}
.select-all input {
  width: auto;
  padding: 0;
  border: 0;
  background: transparent;
  accent-color: var(--accent);
  cursor: pointer;
}
.search {
  width: 220px;
  padding: 8px 11px;
  font-size: 12px;
}
.empty {
  flex: 1;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 18px;
  padding: 30px;
}
.empty-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(220px, 280px));
  gap: 16px;
}
.empty-card {
  background: var(--panel-2);
  border: 1px solid var(--line);
  border-radius: 14px;
  padding: 20px;
  cursor: pointer;
  transition: transform 0.15s ease, border 0.15s ease;
}
.empty-card:hover {
  transform: translateY(-3px);
  border-color: rgba(79, 140, 255, 0.45);
}
.empty-card .ico {
  width: 34px;
  height: 34px;
  border-radius: 10px;
  display: grid;
  place-items: center;
  font-weight: 800;
  color: #cfe0ff;
  background: linear-gradient(135deg, rgba(79, 140, 255, 0.35), rgba(124, 92, 255, 0.25));
  margin-bottom: 12px;
}
.empty-card h3 {
  margin: 0 0 6px;
  font-size: 15px;
}
.empty-card p {
  margin: 0;
  color: var(--muted);
  font-size: 12.5px;
  line-height: 1.65;
}
.empty-tip {
  color: var(--muted);
  font-size: 12.5px;
}
.rows {
  flex: 1;
  overflow: auto;
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.row {
  display: grid;
  grid-template-columns: 22px 92px minmax(0, 1fr) 176px;
  align-items: center;
  gap: 10px;
  padding: 6px 8px;
  background: var(--panel-2);
  border: 1px solid var(--line);
  border-radius: 9px;
}
.pick {
  display: grid;
  place-items: center;
}
.pick input {
  width: auto;
  padding: 0;
  border: 0;
  background: transparent;
  accent-color: var(--accent);
  cursor: pointer;
}
.thumb {
  width: 92px;
  height: 52px;
  border-radius: 6px;
  overflow: hidden;
  background: #0a101a;
  cursor: pointer;
}
.thumb img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}
.thumb.empty {
  display: grid;
  place-items: center;
  color: #4d5f7d;
  font-size: 10.5px;
  white-space: nowrap;
}
.info {
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.headline {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}
.name {
  min-width: 0;
  padding: 0;
  border: 0;
  background: none;
  color: var(--text);
  font: inherit;
  font-weight: 700;
  font-size: 13px;
  text-align: left;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  cursor: pointer;
}
.name:hover {
  color: #dce8ff;
  text-decoration: underline dotted;
  text-underline-offset: 3px;
}
.manual-tag {
  flex: none;
  font-size: 10px;
  font-weight: 600;
  color: #ffd591;
  border: 1px solid rgba(255, 176, 32, 0.35);
  background: rgba(255, 176, 32, 0.08);
  padding: 1px 5px;
  border-radius: 5px;
}
.state {
  flex: none;
  font-size: 10.5px;
  padding: 1px 6px;
  border-radius: 5px;
  border: 1px solid var(--line);
  color: var(--muted);
}
.state.valid {
  color: #a9f0cd;
  border-color: rgba(53, 199, 138, 0.4);
  background: rgba(53, 199, 138, 0.08);
}
.state.invalid {
  color: #ff9aa8;
  border-color: rgba(255, 90, 110, 0.35);
  background: rgba(255, 90, 110, 0.08);
}
.filter-sep {
  width: 1px;
  align-self: stretch;
  margin: 3px 2px;
  background: var(--line);
}
.filters .quality-chip.active {
  background: rgba(120, 96, 255, 0.22);
  color: var(--text);
}
.quality {
  flex: none;
  font-size: 10px;
  font-weight: 600;
  padding: 1px 5px;
  border-radius: 5px;
  border: 1px solid var(--line);
  color: var(--muted);
}
.quality.q-hd {
  color: #8fc4ff;
  border-color: rgba(79, 140, 255, 0.4);
  background: rgba(79, 140, 255, 0.1);
}
.quality.q-4k {
  color: #c9b3ff;
  border-color: rgba(140, 96, 255, 0.45);
  background: rgba(140, 96, 255, 0.12);
}
.quality.q-8k {
  color: #ffcf8a;
  border-color: rgba(255, 176, 32, 0.45);
  background: rgba(255, 176, 32, 0.12);
}
.quality-pick {
  position: relative;
  font-size: 12px;
  color: var(--muted);
}
.quality-pick summary {
  list-style: none;
  cursor: pointer;
  padding: 5px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  white-space: nowrap;
}
.quality-pick summary::-webkit-details-marker {
  display: none;
}
.quality-pick[open] summary {
  color: var(--text);
  border-color: rgba(120, 96, 255, 0.5);
}
.quality-menu {
  position: absolute;
  right: 0;
  top: calc(100% + 6px);
  z-index: 40;
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 8px 10px;
  background: var(--panel-2);
  border: 1px solid var(--line);
  border-radius: 10px;
  box-shadow: 0 12px 30px rgba(0, 0, 0, 0.4);
}
.quality-menu label {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--text);
  white-space: nowrap;
  cursor: pointer;
}
.latency {
  flex: none;
  font-size: 11px;
  color: var(--muted);
}
.name-edit {
  display: flex;
  gap: 6px;
  align-items: center;
  min-width: 0;
}
.name-edit input {
  flex: 1;
  min-width: 0;
  padding: 4px 8px;
  font-size: 12.5px;
}
.name-edit button {
  flex: none;
}
.url {
  font-size: 11px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sub {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
  min-width: 0;
  font-size: 11.5px;
}
.rec {
  font-size: 12px;
  color: #bcd3ff;
  display: flex;
  align-items: center;
  gap: 6px;
}
.rec .dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--ok);
  box-shadow: 0 0 8px rgba(53, 199, 138, 0.8);
}
.rec em {
  font-style: normal;
  color: var(--muted);
  font-size: 11px;
}
.correct {
  font-size: 11px;
  color: #ffd591;
  background: rgba(255, 176, 32, 0.08);
  border: 1px dashed rgba(255, 176, 32, 0.35);
  padding: 1px 7px;
  border-radius: 6px;
}
.ops {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 5px;
}
.ops button {
  padding-left: 4px;
  padding-right: 4px;
  white-space: nowrap;
}
@media (max-width: 980px) {
  .row {
    grid-template-columns: 20px 76px minmax(0, 1fr) 152px;
  }
  .thumb {
    width: 76px;
    height: 44px;
  }
}
.lightbox {
  position: fixed;
  inset: 0;
  background: rgba(4, 7, 12, 0.85);
  backdrop-filter: blur(6px);
  display: grid;
  place-items: center;
  z-index: 50;
  padding: 30px;
}
.lightbox-inner {
  max-width: 70vw;
  max-height: 72vh;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.lightbox img {
  max-width: 68vw;
  max-height: 56vh;
  border-radius: 12px;
  border: 1px solid var(--line);
  box-shadow: 0 24px 60px rgba(0, 0, 0, 0.55);
}
.lightbox-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: 12px;
  padding: 10px 14px;
}
.lightbox-bar .name-edit {
  flex: 1;
  min-width: 240px;
}
.lightbox-bar code {
  color: var(--muted);
  font-size: 11px;
  max-width: 50vw;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.lightbox-empty {
  width: 56vw;
  max-width: 720px;
  height: 36vh;
  display: grid;
  place-items: center;
  color: var(--muted);
  background: #0a101a;
  border: 1px solid var(--line);
  border-radius: 12px;
}
.lightbox-nav {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 14px;
}
.lightbox-pos {
  min-width: 64px;
  text-align: center;
  font-size: 12px;
  color: var(--muted);
}
.cast-mask {
  position: fixed;
  inset: 0;
  background: rgba(4, 7, 12, 0.82);
  backdrop-filter: blur(6px);
  display: grid;
  place-items: center;
  z-index: 55;
  padding: 24px;
}
.cast-panel {
  width: min(560px, 92vw);
  max-height: 82vh;
  overflow: auto;
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding: 16px 18px 18px;
  border-radius: 14px;
  border: 1px solid var(--line);
  background: var(--panel);
  box-shadow: 0 24px 60px rgba(0, 0, 0, 0.55);
}
.cast-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
}
.cast-target {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 10px 12px;
  border-radius: 10px;
  border: 1px solid var(--line);
  background: #0a101a;
}
.cast-target-name {
  font-size: 13px;
}
.cast-target code {
  font-size: 11px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.cast-modes {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 10px;
}
.cast-mode {
  display: flex;
  flex-direction: column;
  gap: 6px;
  text-align: left;
  padding: 10px 12px;
  border-radius: 10px;
  border: 1px solid var(--line);
  background: #0a101a;
  color: var(--text);
  cursor: pointer;
}
.cast-mode b {
  font-size: 13px;
}
.cast-mode span {
  font-size: 11px;
  color: var(--muted);
  line-height: 1.5;
}
.cast-mode.active {
  border-color: rgba(79, 140, 255, 0.55);
  background: rgba(79, 140, 255, 0.1);
}
.cast-devices {
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.cast-devices-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 12px;
  color: var(--muted);
}
.cast-device {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 12px;
  border-radius: 10px;
  border: 1px solid var(--line);
  background: #0a101a;
  color: var(--text);
  cursor: pointer;
}
.cast-device:hover:not(:disabled) {
  border-color: rgba(79, 140, 255, 0.5);
}
.cast-device:disabled {
  opacity: 0.6;
  cursor: default;
}
.cast-device-name {
  flex: 1;
  text-align: left;
  font-size: 13px;
}
.cast-device-ip {
  font-size: 11px;
  color: var(--muted);
}
.cast-device-state {
  font-size: 11px;
  color: #8fb8ff;
}
.cast-tip {
  font-size: 12px;
  color: var(--muted);
  padding: 4px 2px;
  word-break: break-all;
}
.cast-tip.err {
  color: #ffb5bd;
}
.cast-tip.ok {
  color: #a9f0cd;
}
.cast-tip code {
  font-size: 11px;
}
.cast-diag {
  font-size: 11px;
  color: var(--muted);
}
.cast-diag summary {
  cursor: pointer;
  padding: 2px 0;
}
.cast-diag-line {
  display: flex;
  gap: 8px;
  padding: 2px 0;
  border-bottom: 1px dashed var(--line);
}
.cast-diag-line code {
  flex: 1;
  font-size: 11px;
  word-break: break-all;
}
.cast-diag-kind {
  min-width: 52px;
  color: #8fb8ff;
}
.cast-url-row {
  display: flex;
  align-items: center;
  gap: 8px;
}
.cast-url-row code {
  flex: 1;
  font-size: 11px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.cast-head-actions {
  display: flex;
  gap: 8px;
}
.cast-row {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 8px 10px;
  border-radius: 8px;
  border: 1px solid var(--line);
  background: #0a101a;
}
.cast-row-main {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}
.cast-row-name {
  font-size: 13px;
}
.cast-row-meta {
  font-size: 11px;
  color: var(--muted);
  white-space: nowrap;
}
.cast-row-url {
  font-size: 11px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.cast-foot {
  display: flex;
  justify-content: flex-end;
}
.toast {
  position: fixed;
  bottom: 22px;
  left: 50%;
  transform: translateX(-50%);
  background: #1b2740;
  border: 1px solid var(--line);
  color: var(--text);
  padding: 10px 16px;
  border-radius: 10px;
  font-size: 12.5px;
  box-shadow: 0 14px 30px rgba(0, 0, 0, 0.4);
  z-index: 60;
}
</style>
