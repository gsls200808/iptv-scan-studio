import { invoke } from "@tauri-apps/api/core";
import type {
  CastEntry,
  CastServerInfo,
  DlnaDevice,
  DlnaPushResult,
  EnvInfo,
  PlaylistPreview,
  ScanItem,
  ScanRequest,
} from "./types";

export const getEnvInfo = () => invoke<EnvInfo>("get_env_info");

export const estimateExpression = (expression: string) =>
  invoke<number>("estimate_expression", { expression });

export const previewPlaylist = (source: string) =>
  invoke<PlaylistPreview>("preview_playlist", { source });

export const startScan = (req: ScanRequest) => invoke<void>("start_scan", { req });

export const stopScan = () => invoke<void>("stop_scan");

export const getResults = () => invoke<ScanItem[]>("get_results");

export const exportPlaylist = (
  path: string,
  onlyValid: boolean,
  preferRecognized: boolean,
  qualities: string[],
) => invoke<number>("export_playlist", { path, onlyValid, preferRecognized, qualities });

export const recognizeItems = (ids: number[], recapture: boolean, useOcr: boolean) =>
  invoke<number>("recognize_items", { ids, recapture, useOcr });

export const renameItem = (id: number, name: string) =>
  invoke<ScanItem>("rename_item", { id, name });

export const dlnaDiscover = (timeoutMs?: number) =>
  invoke<DlnaDevice[]>("dlna_discover", { timeoutMs });

export const dlnaPush = (
  url: string,
  mode: "direct" | "relay",
  device: DlnaDevice,
  title: string,
) => invoke<DlnaPushResult>("dlna_push", { url, mode, device, title });

export const castServerInfo = () => invoke<CastServerInfo>("cast_server_info");

export const castLog = () => invoke<CastEntry[]>("cast_log");

export const castClear = () => invoke<void>("cast_clear");

export const castExport = (path: string) => invoke<number>("cast_export", { path });
