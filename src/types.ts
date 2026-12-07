export interface TopK {
  channel: string;
  p: number;
}

export interface ScanItem {
  id: number;
  name: string;
  manual_name: string | null;
  url: string;
  group: string;
  status: string;
  reason: string;
  latency_ms: number;
  width: number;
  height: number;
  quality: string;
  screenshot: string | null;
  frames: string[];
  recognized: string | null;
  confidence: number;
  margin: number;
  source: string;
  corrected: string | null;
  topk: TopK[];
  note: string;
}

export interface Progress {
  phase: string;
  total: number;
  done: number;
  valid: number;
  invalid: number;
  message: string;
}

export interface EnvInfo {
  ffmpeg: boolean;
  ffmpeg_version: string;
  model_ready: boolean;
  model_classes: number;
  model_created_at: string;
  ocr_ready: boolean;
  ort_ready: boolean;
  models_dir: string;
  screenshots_dir: string;
  running: boolean;
}

export interface ScanRequest {
  mode: "blind" | "playlist";
  expressions: string[];
  playlist_sources: string[];
  concurrency?: number;
  timeout_ms?: number;
  max_urls?: number;
  auto_capture?: boolean;
  auto_recognize?: boolean;
  use_ocr?: boolean;
}

export interface PlaylistPreview {
  total: number;
  sample: { name: string; url: string; group: string }[];
}

export interface DlnaDevice {
  name: string;
  ip: string;
  location: string;
  control_url: string;
}

export interface DlnaPushResult {
  mode: string;
  play_url: string;
}

export interface DlnaDiag {
  at: number;
  kind: string;
  detail: string;
}

export interface CastEntry {
  id: number;
  /** in = 手机投屏到本机，out = 本机推送到电视 */
  origin: string;
  name: string;
  url: string;
  play_url: string;
  mode: string;
  device: string;
  created_at: number;
}

export interface CastServerInfo {
  port: number;
  origin: string;
  playlist_url: string;
  renderer_name: string;
  description_url: string;
  renderer_ready: boolean;
  diagnostics: DlnaDiag[];
}
