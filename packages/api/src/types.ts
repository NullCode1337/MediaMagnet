import type { AnyConfig, DownloadOptions, PendingDownload } from "./config";

export interface CookieInput {
  type: "FilePath" | "Content";
  value: string;
}

export interface IdEvent {
  id: string;
}

export interface ValueEvent<T> {
  id: string;
  value: T;
}

export interface NotificationEvent {
  level: import("./config").NotificationLevel;
  message: string;
}

/** Every stream event the UI listens to, independent of how it is carried. */
export type TransportEvent =
  | { type: "download-started"; id: string }
  | {
      type: "download-finished";
      id: string;
      /** Output files relative to the server's download root. */
      files?: string[];
    }
  | { type: "download-progress"; id: string; value: number }
  | { type: "download-status"; id: string; value: string }
  | { type: "download-error"; id: string; value: string }
  | { type: "download-state"; id: string; value: string }
  | { type: "notification"; level: NotificationEvent["level"]; message: string };

export type Unsubscribe = () => void;

/** A job the host is still running or holding, as returned by `listJobs`. */
export interface ActiveJob {
  id: string;
  url: string;
  state: "running" | "paused" | "finished" | "cancelled" | "failed" | string;
  files: string[];
}

/** A newer desktop build reported by the Tauri updater. */
export interface UpdateInfo {
  version: string;
  currentVersion: string;
  body?: string;
  date?: string;
}

export interface UpdateProgress {
  downloaded: number;
  /** Total size in bytes, when the server reports it. */
  contentLength: number | null;
}

/** Outcome of a backend reinstall; `output` is the installer's console log. */
export interface ToolUpdateResult {
  ok: boolean;
  output: string;
  error?: string;
}

/** Where a resolved backend comes from: `preinstalled` is a local install. */
export type ToolSource = "preinstalled" | "system" | "bundled" | "overlay";

export interface ToolInfo {
  name: string;
  available: boolean;
  source: ToolSource | null;
  version: string | null;
  program: string | null;
  args: string[];
  error?: string;
}

/**
 * Everything the UI needs from its host. The desktop app implements this over
 * Tauri IPC, the browser build over `/api/v1`. Nothing under
 * `packages/ui/src` may import `@tauri-apps/*` or issue HTTP requests itself.
 */
export interface Transport extends Environment {
  /** `desktop` enables the titlebar, window controls and native-shell behaviour. */
  readonly kind: "desktop" | "http";

  /** Version reported by the host: the desktop bundle or the server. */
  appVersion(): Promise<string>;
  /** Open an external link in the user's browser. */
  openUrl(url: string): Promise<void>;

  // downloads
  download(url: string, id: string, options?: DownloadOptions): Promise<void>;
  pause(id: string): Promise<void>;
  /** Resumes a paused job where the host keeps its request (browser server). */
  resume?(id: string): Promise<void>;
  cancel(id: string, url: string): Promise<void>;
  cancelAll(): Promise<void>;
  saveJobFiles?(id: string, files: string[]): Promise<void>;
  /** Jobs the host still tracks, so a reloaded browser can rebuild its list. */
  listJobs?(): Promise<ActiveJob[]>;
  /** URLs kept from downloads that failed before the last desktop restart. */
  pendingFailedDownloads?(): Promise<string[]>;
  /** Forgets the saved failed-download URLs. */
  clearFailedDownloads?(): Promise<void>;
  /** Jobs that were still downloading or paused when the desktop app closed. */
  pendingDownloads?(): Promise<PendingDownload[]>;
  /** Replaces the saved list of unfinished jobs. */
  savePendingDownloads?(jobs: PendingDownload[]): Promise<void>;

  // settings
  settings(): Promise<AnyConfig>;
  updateSettings(config: AnyConfig): Promise<AnyConfig>;
  resetSettings(): Promise<AnyConfig>;
  checkDownloadPath(path: string): Promise<void>;
  /** Percentage of the download filesystem in use. */
  freeSpace(): Promise<number>;

  // cookies
  saveCookie(domain: string, input: CookieInput): Promise<string>;
  getCookies(): Promise<Record<string, string>>;
  /** Contents of a stored cookie jar, addressed by a path from `getCookies`. */
  getCookieContent(path: string): Promise<string>;
  clearCookies(): Promise<void>;
  deleteCookie(path: string): Promise<void>;

  // app updates (desktop only)
  /** Whether this install can replace itself (AppImage, deb, rpm, MSI, NSIS, app). */
  supportsUpdates(): Promise<boolean>;
  checkForUpdates(): Promise<UpdateInfo | null>;
  installUpdate(onProgress?: (progress: UpdateProgress) => void): Promise<void>;
  relaunchApp(): Promise<void>;

  // tools
  /** Resolves each backend, probing it. Slow first call: interpreters are started. */
  listTools(): Promise<ToolInfo[]>;
  /** Reinstalls yt-dlp, gallery-dl and spotdl into the writable overlay. */
  updateTools(onOutput?: (chunk: string) => void): Promise<ToolUpdateResult>;

  // notifications
  notify(message: string): Promise<void>;

  // events
  subscribe(handler: (event: TransportEvent) => void): Unsubscribe;
}

/** Platform services. Identical interface on both transports, different backends. */
export interface Environment {
  platform(): string;

  readClipboard(): Promise<string>;
  writeClipboard(text: string): Promise<void>;
  openPath(path: string): Promise<void>;
  /** The directory downloads actually land in, after the host's path rule. */
  downloadRoot(): Promise<string>;
  uses24HourClock(): Promise<boolean>;

  open(options: OpenOptions): Promise<string | null>;
  save(options: SaveOptions): Promise<string | null>;
  ask(message: string, options?: AskOptions): Promise<boolean>;
  readTextFile(path: string): Promise<string>;
  writeTextFile(path: string, contents: string): Promise<void>;

  /** Window operations. The HTTP build renders no titlebar, so these never run. */
  window: WindowControl;
}

export interface OpenOptions {
  directory?: boolean;
  multiple?: boolean;
  defaultPath?: string;
  filters?: { name: string; extensions: string[] }[];
}

export interface SaveOptions {
  title?: string;
  defaultPath?: string;
  filters?: { name: string; extensions: string[] }[];
}

export interface AskOptions {
  title?: string;
  kind?: "info" | "warning" | "error";
  okLabel?: string;
  cancelLabel?: string;
}

export interface WindowControl {
  isMaximized(): Promise<boolean>;
  onResized(handler: () => void): Unsubscribe;
  setAlwaysOnTop(value: boolean): Promise<void>;
  setSize(width: number, height: number): Promise<void>;
  center(): Promise<void>;
  unmaximize(): Promise<void>;
  toggleMaximize(): Promise<void>;
  close(): Promise<void>;
  onBackButtonPress(handler: () => void): Unsubscribe;
}

export const nullWindow: WindowControl = {
  isMaximized: async () => false,
  onResized: () => () => {},
  setAlwaysOnTop: async () => {},
  setSize: async () => {},
  center: async () => {},
  unmaximize: async () => {},
  toggleMaximize: async () => {},
  close: async () => {},
  onBackButtonPress: () => () => {},
};
