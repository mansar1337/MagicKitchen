// MagicKitchen — Frontend Application
import { invoke as tauriInvoke } from '@tauri-apps/api/core';
import { listen as tauriListen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';

// ─── Safe invoke wrapper ─────────────────────────────────────────────────
const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

interface TaskExtras {
  /// Позволяет вернуть свёрнутую в фон задачу её экран (редактор или отчёт).
  restore?: () => void;
  restoreLabel?: string;
  /// Показывать кнопку возврата только после завершения задачи: пока
  /// операция идёт, её экран закрыт, а прогресс виден в самом доке.
  restoreWhenDone?: boolean;
  /// Вызывается после завершения/ошибки команды, чтобы фоновый сценарий
  /// мог обновить проводник или снять локальный флаг.
  onSettled?: (ok: boolean, result: unknown) => void;
  /// Получает id созданной задачи, чтобы экран мог фильтровать события
  /// прогресса именно своей операции.
  onTask?: (taskId: number) => void;
  /// Команда сама регистрирует задачи (например, по одной на раздел
  /// payload.bin), поэтому общую задачу для неё создавать не нужно.
  skipTask?: boolean;
}

/// Команды, которые принимают `task_id` и присылают его в событиях
/// прогресса: так параллельные задачи не путают прогресс друг друга.
const PROGRESS_TASK_COMMANDS = new Set([
  'unpack_image',
  'extract_image_files',
  'pack_section',
  'extract_super_partitions',
  'pack_super',
  'import_images',
  'apk_disassemble',
  'apk_resources_table',
  'apk_reset_resources_table',
  'apk_xml_open',
  'apk_xml_reset',
  'arsc_unpack',
  'arsc_reset_table',
  'arsc_pack',
  'apk_build',
  'selinux_check',
  'selinux_plan',
  'selinux_apply',
  'import_plugin',
  'delete_plugin',
  'apply_plugin',
  'unapply_plugin',
]);

async function invoke<T>(
  cmd: string,
  args?: Record<string, unknown>,
  taskExtras?: TaskExtras,
): Promise<T> {
  if (!isTauri) {
    // Browser fallback for development
    console.warn(`[Browser fallback] invoke(${cmd})`);
    return null as T;
  }

  const task = taskExtras?.skipTask ? null : startTaskForCommand(cmd, args, taskExtras);
  if (task && taskExtras?.onTask) {
    try {
      taskExtras.onTask(task.id);
    } catch (err) {
      console.error('Task start handler failed:', err);
    }
  }
  const callArgs = task && PROGRESS_TASK_COMMANDS.has(cmd)
    ? { ...(args || {}), taskId: task.id }
    : args;
  try {
    const result = await tauriInvoke<T>(cmd, callArgs);
    if (task) finishKitchenTask(task.id);
    if (taskExtras?.onSettled) {
      try {
        taskExtras.onSettled(true, result);
      } catch (err) {
        console.error('Task settle handler failed:', err);
      }
    }
    return result;
  } catch (err) {
    if (task) {
      if (isCancelledError(err) || task.cancelRequested) markKitchenTaskCancelled(task.id);
      else failKitchenTask(task.id, errorText(err));
    }
    if (taskExtras?.onSettled) {
      try {
        taskExtras.onSettled(false, err);
      } catch (settleErr) {
        console.error('Task settle handler failed:', settleErr);
      }
    }
    throw err;
  }
}

async function pickDirectory(title: string, defaultPath?: string): Promise<string | null> {
  if (!isTauri) return null;
  return openFolderPicker(title, defaultPath || '/');
}

async function openDialog(options?: Record<string, unknown>): Promise<string | string[] | null> {
  if (!isTauri) {
    // Browser fallback for `npm run dev` without the desktop shell.
    const input = document.createElement('input');
    input.type = 'file';
    input.multiple = true;
    input.accept = '.img';
    return new Promise((resolve) => {
      input.onchange = () => {
        if (input.files) {
          const files = Array.from(input.files).map(f => f.name);
          resolve(files);
        } else {
          resolve(null);
        }
      };
      input.click();
    });
  }

  const opts = (options || {}) as any;
  if (opts.directory) {
    return openFolderPicker(
      String(opts.title || 'Choose folder'),
      String(opts.defaultPath || state.kitchenPath || '/'),
    );
  }

  const filters = Array.isArray(opts.filters) ? opts.filters : [];
  const extensions: string[] = [];
  for (const filter of filters) {
    if (!Array.isArray(filter?.extensions)) continue;
    for (const ext of filter.extensions) {
      const value = String(ext || '').trim();
      if (value) extensions.push(value);
    }
  }
  return openFilePicker({
    title: typeof opts.title === 'string' ? opts.title : 'Choose file',
    multiple: !!opts.multiple,
    extensions,
    defaultPath: typeof opts.defaultPath === 'string' ? opts.defaultPath : undefined,
  });
}

// ─── Собственные окна сообщений и подтверждений ─────────────────────
interface MessageDialogOptions {
  title?: string;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
}

function closeMessageDialog(result: boolean) {
  if (!messageDialogResolve) return;
  els.modalMessage?.classList.remove('active');
  const resolve = messageDialogResolve;
  messageDialogResolve = null;
  resolve(result);
}

function showMessageDialog(
  message: string,
  options: MessageDialogOptions,
  mode: 'alert' | 'confirm',
): Promise<boolean> {
  if (messageDialogResolve) {
    const previous = messageDialogResolve;
    messageDialogResolve = null;
    previous(false);
  }

  const title = options.title || (mode === 'confirm' ? 'Confirm' : 'Notice');
  const confirmLabel = options.confirmLabel || (mode === 'confirm' ? 'Confirm' : 'OK');
  const cancelLabel = options.cancelLabel || 'Cancel';
  const cancelBtn = els.btnMessageCancel as HTMLButtonElement;
  const confirmBtn = els.btnMessageConfirm as HTMLButtonElement;

  els.messageTitle!.textContent = title;
  els.messageBody!.textContent = message;
  cancelBtn.textContent = cancelLabel;
  cancelBtn.classList.toggle('hidden', mode === 'alert');
  confirmBtn.textContent = confirmLabel;
  confirmBtn.classList.toggle('btn-accent', !options.danger);
  confirmBtn.classList.toggle('btn-danger', !!options.danger);
  els.modalMessage!.classList.add('active');

  window.setTimeout(() => {
    if (!els.modalMessage?.classList.contains('active')) return;
    (options.danger ? cancelBtn : confirmBtn).focus();
  }, 0);

  return new Promise((resolve) => {
    messageDialogResolve = resolve;
  });
}

function uiAlert(message: string, title = 'Notice'): Promise<void> {
  return showMessageDialog(String(message), { title, confirmLabel: 'OK' }, 'alert')
    .then(() => undefined);
}

function uiConfirm(message: string, options: MessageDialogOptions = {}): Promise<boolean> {
  return showMessageDialog(String(message), options, 'confirm');
}

// ─── State ────────────────────────────────────────────────────────────

/// Вкладки левой панели. `plugins` и `tools` пока содержат только
/// заглушки, но переключаться на них можно уже сейчас.
type ViewName = 'projects' | 'images' | 'plugins' | 'explorer' | 'tools' | 'settings';

const VIEW_IDS: Record<ViewName, string> = {
  projects: 'view-projects',
  images: 'view-images',
  plugins: 'view-plugins',
  explorer: 'view-explorer',
  tools: 'view-tools',
  settings: 'view-settings',
};

/// Состояние встроенного редактора. `saved` — содержимое на момент
/// последнего сохранения: по нему считаются несохранённые правки.
interface EditorState {
  path: string;
  name: string;
  saved: string;
  /// Файл открылся и его можно править. У бинарника и слишком большого
  /// файла здесь false, и остаётся только кнопка внешней программы.
  readable: boolean;
  note: string;
  noteError: boolean;
  /// Для XML внутри apk: исходная запись и apk, из которого её можно
  /// заново разобрать кнопкой Reset XML.
  xml: { apkPath: string; entry: string } | null;
}

/// Состояние поиска по открытому файлу. Совпадения считаются по всему
/// тексту сразу, а не по мере отрисовки строк: иначе переход к
/// следующему совпадению пришлось бы искать заново.
interface FindState {
  open: boolean;
  query: string;
  /// Смещения начал совпадений в тексте, по возрастанию.
  matches: number[];
  /// Индекс текущего совпадения в `matches`, -1 когда совпадений нет.
  current: number;
}

type HexTarget =
  | { kind: 'disk'; path: string }
  | { kind: 'apk'; path: string; entry: string };

interface HexEdit {
  index: number;
  before: number;
  after: number;
  time: number;
}

interface HexSearchState {
  mode: 'hex' | 'text';
  query: string;
  matches: number[];
  current: number;
  searched: boolean;
}

/// Состояние HEX-редактора. Байты лежат в `Uint8Array`, а `modified`
/// хранит только реально изменённые смещения: сравнивать весь файл на
/// каждое нажатие клавиши было бы дорого даже для 16 МиБ.
interface HexState {
  open: boolean;
  target: HexTarget | null;
  name: string;
  path: string;
  bytes: Uint8Array;
  original: Uint8Array;
  modified: Set<number>;
  cursor: number;
  anchor: number;
  mode: 'hex' | 'ascii';
  nibble: 0 | 1;
  undo: HexEdit[];
  redo: HexEdit[];
  note: string;
  noteError: boolean;
  loading: boolean;
  saving: boolean;
  search: HexSearchState;
}

function emptyHexState(): HexState {
  return {
    open: false,
    target: null,
    name: '',
    path: '',
    bytes: new Uint8Array(0),
    original: new Uint8Array(0),
    modified: new Set<number>(),
    cursor: 0,
    anchor: 0,
    mode: 'hex',
    nibble: 0,
    undo: [],
    redo: [],
    note: '',
    noteError: false,
    loading: false,
    saving: false,
    search: { mode: 'hex', query: '', matches: [], current: -1, searched: false },
  };
}

/// Запись в библиотеке плагинов и результат применения к выбранному проекту.
interface PluginsState {
  list: any[];
  /// Проект, к которому применяются/от которого снимаются плагины.
  selectedProject: string;
  /// Распакованные разделы выбранного проекта (для проверки целей).
  sections: string[];
  loading: boolean;
  busy: boolean;
  busyId: string;
  note: { text: string; error: boolean } | null;
}

function emptyPluginsState(): PluginsState {
  return {
    list: [],
    selectedProject: '',
    sections: [],
    loading: false,
    busy: false,
    busyId: '',
    note: null,
  };
}

/// Что сейчас открыто в проводнике. Разделов и apk три источника, но
/// смотрятся они одинаково — папка с файлами, — поэтому различаются
/// только тем, откуда список файлов берётся.
interface ExplorerSource {
  /// `section` — распакованный раздел, `apk` — архив, `smali` —
  /// разобранный dex, `arsc` — самостоятельная таблица ресурсов.
  kind: 'section' | 'apk' | 'smali' | 'arsc';
  /// Подпись в списке разделов.
  name: string;
  /// Папка раздела, файл apk или папка со smali.
  path: string;
  /// Apk, из которого разобран smali: нужен, чтобы собрать его обратно.
  apkPath?: string;
  /// Какой dex разобран в этой папке smali.
  dex?: string;
  /// Размер самостоятельного `.arsc` для строки в списке.
  size?: number;
}

/// Открытый smali-файл в редакторе dex. Живёт в памяти, чтобы переход
/// по классам не терял несохранённые правки.
interface DexBuffer {
  content: string;
  saved: string;
}

/// Режим поиска в боковой панели dex.
type DexSearchMode = 'names' | 'code';

/// Результат поиска по dex в боковой панели.
interface DexSearchState {
  mode: DexSearchMode;
  query: string;
  hits: any[];
  filesScanned: number;
  truncated: boolean;
  loading: boolean;
  error: string;
}

/// Состояние редактора dex: выбранный dex, классы, буферы smali и
/// поиск. Сам dex разбирает APKEditor, а редактор работает с его smali.
interface DexState {
  open: boolean;
  apkPath: string;
  apkName: string;
  dexes: any[];
  dex: string;
  classesByDex: Map<string, any[]>;
  modifiedByDex: Map<string, Set<string>>;
  selectedByDex: Map<string, string>;
  buffers: Map<string, DexBuffer>;
  selected: string;
  filter: string;
  search: DexSearchState | null;
  find: FindState;
  loading: boolean;
  loadingError: boolean;
  loadingTitle: string;
  loadingDesc: string;
  progress: number | null;
  /// Можно ли свернуть текущую операцию в док задач (идёт разбор или сборка).
  backgroundable: boolean;
  /// id задачи текущего разбора/сборки для фильтрации событий прогресса.
  activeTaskId: number | null;
  classLoading: boolean;
  saving: boolean;
  classesError: string;
  building: boolean;
  note: string;
  noteTone: '' | 'error' | 'success';
  pending: {
    apkPath: string;
    dexes: any[];
    selected: Set<string>;
    primary?: string;
  } | null;
  token: number;
  classSeq: number;
  searchSeq: number;
}

function emptyDexState(): DexState {
  return {
    open: false,
    apkPath: '',
    apkName: '',
    dexes: [],
    dex: '',
    classesByDex: new Map(),
    modifiedByDex: new Map(),
    selectedByDex: new Map(),
    buffers: new Map(),
    selected: '',
    filter: '',
    search: null,
    find: { open: false, query: '', matches: [], current: -1 },
    loading: false,
    loadingError: false,
    loadingTitle: '',
    loadingDesc: '',
    progress: null,
    backgroundable: false,
    activeTaskId: null,
    classLoading: false,
    saving: false,
    classesError: '',
    building: false,
    note: '',
    noteTone: '',
    pending: null,
    token: 0,
    classSeq: 0,
    searchSeq: 0,
  };
}

interface ResourceLocation {
  packageIndex: number;
  specIndex: number;
  typeIndex: number;
  entryIndex: number;
}

interface ResourceState {
  /// `apk` — таблица внутри apk, `arsc` — самостоятельный `.arsc`.
  mode: 'apk' | 'arsc';
  /// Исходный apk или `.arsc`, который заменяет сборка.
  targetPath: string;
  /// JSON-таблица, которую правит редактор.
  path: string;
  data: any;
  saved: string;
  /// Были ли изменения в data с момента чтения/сохранения. Отдельный
  /// флаг: сравнивать многомегабайтный JSON на каждый рендер слишком дорого.
  dirty: boolean;
  /// Идёт сборка apk или упаковка `.arsc`: правки на это время закрыты,
  /// а прогресс показывается прямо внизу редактора.
  building: boolean;
  progress: number | null;
  /// id задачи сборки для фильтрации событий прогресса.
  activeTaskId: number | null;
  note: string;
  noteError: boolean;
  packageIndex: number | null;
  typeKey: string | null;
  selected: ResourceLocation | null;
  filter: string;
}

function emptyResourceState(): ResourceState {
  return {
    mode: 'apk',
    targetPath: '',
    path: '',
    data: null,
    saved: '',
    dirty: false,
    building: false,
    progress: null,
    activeTaskId: null,
    note: '',
    noteError: false,
    packageIndex: null,
    typeKey: null,
    selected: null,
    filter: '',
  };
}

interface SelinuxSettings {
  strictNeverallow: boolean;
  allowPlatEdits: boolean;
  checkLabels: boolean;
  toolDir: string;
}

interface SelinuxPartition {
  name: string;
  path: string;
  hasSelinux: boolean;
}

interface SelinuxState {
  open: boolean;
  projectName: string;
  settings: SelinuxSettings;
  partitions: SelinuxPartition[];
  selectedPartitions: Set<string>;
  checking: boolean;
  planning: boolean;
  applying: boolean;
  progress: number;
  progressStage: string;
  report: any | null;
  message: string;
  messageError: boolean;
  fixPlan: any | null;
  fixSelected: number;
  /// Итог последнего применения правок: нужен, чтобы открыть отчёт
  /// после сворачивания операции в фон.
  lastApplied: { applied: any[]; backupDir: string | null } | null;
}

function emptySelinuxSettings(): SelinuxSettings {
  return { strictNeverallow: false, allowPlatEdits: false, checkLabels: false, toolDir: '' };
}

/// Запись в тасклисте кухни: одна длинная операция бэкенда.
type TaskStatus = 'running' | 'done' | 'error' | 'cancelled';
type TaskEvent = 'pack' | 'apk' | 'payload' | 'selinux' | 'super' | null;

interface KitchenTask {
  id: number;
  title: string;
  /// Что именно делается (формат, путь, проект) — остаётся и после завершения.
  detail: string;
  status: TaskStatus;
  /// Текущая стадия из события прогресса.
  stage: string;
  progress: number | null;
  event: TaskEvent;
  startedAt: number;
  finishedAt: number | null;
  error: string;
  /// Можно ли попросить бэкенд остановить задачу.
  cancellable: boolean;
  /// Пользователь уже нажал Cancel: ждём, пока команда завершится.
  cancelRequested: boolean;
  /// Кнопка «Open» в списке задач для свёрнутых в фон операций.
  restore?: () => void;
  restoreLabel?: string;
  restoreWhenDone?: boolean;
}

function emptySelinuxState(): SelinuxState {
  return {
    open: false,
    projectName: '',
    settings: emptySelinuxSettings(),
    partitions: [],
    selectedPartitions: new Set<string>(),
    checking: false,
    planning: false,
    applying: false,
    progress: 0,
    progressStage: '',
    report: null,
    message: '',
    messageError: false,
    fixPlan: null,
    fixSelected: 0,
    lastApplied: null,
  };
}

let state = {
  currentView: 'projects' as ViewName,
  projects: [] as any[],
  images: [] as any[],
  /// Пути образов, выбранных для пакетной распаковки в списке Images.
  imageSelection: new Set<string>(),
  /// Имена распакованных разделов, выбранных для пакетной упаковки.
  sectionSelection: new Set<string>(),
  currentProject: null as any,
  selectedImage: null as any,
  superPack: {
    candidates: [] as any[],
    selected: new Set<string>(),
    metadata: null as any,
    loading: false,
  },
  superMetadata: null as any,
  superInfo: {
    open: false,
    loading: false,
    images: [] as any[],
    selectedPath: '',
    info: null as any,
    error: '',
  },
  payloadPartitions: [] as any[],
  selectedPartitions: new Set<string>(),
  partitionFilter: '',
  imageFiles: [] as any[],
  imageTree: new Map<string, FileNode>(),
  selectedFiles: new Set<string>(),
  collapsedDirs: new Set<string>(),
  extractFilter: '',
  sections: [] as any[],
  explorerSection: null as ExplorerSource | null,
  explorerApks: [] as any[],
  explorerArsc: [] as any[],
  /// Apk, найденные не в корне проекта, а внутри разделов: в общий
  /// список они не попадают, но открываться должны так же.
  explorerExtraSources: [] as ExplorerSource[],
  apkTool: { available: false, path: null as string | null },
  dex: emptyDexState(),
  explorerPath: '',
  explorerEntries: [] as any[],
  explorerFilter: '',
  editor: {
    path: '',
    name: '',
    saved: '',
    readable: false,
    note: '',
    noteError: false,
    xml: null,
  } as EditorState,
  hex: emptyHexState(),
  resources: emptyResourceState(),
  find: {
    open: false,
    query: '',
    /// Смещения beginnings совпадений в тексте, по возрастанию.
    matches: [] as number[],
    current: -1,
  } as FindState,
  progress: 0,
  progressInterval: null as any,
  usingRealProgress: false,
  apkProgressActive: false,
  kitchenPath: '',
  plugins: emptyPluginsState(),
  selinux: emptySelinuxState(),
  tasks: [] as KitchenTask[],
  taskSeq: 0,
};

let pendingDeleteProject: string | null = null;
let pendingDeleteSection: any = null;
let pickerMode: PickerMode = 'file';
let pickerMultiple = false;
let pickerExtensions: string[] = [];
let pickerPath = '';
let pickerParent = '';
let pickerEntries: PickerEntry[] = [];
let pickerSelected = new Set<string>();
let pickerBusy = false;
let pickerSeq = 0;
let pickerResolve: ((result: string | string[] | null) => void) | null = null;
let pickerPlaces: PickerPlace[] = [];
let pickerPlacesKey = '';
let pickerSearch = '';
let pickerFallbackPath = '';
let pickerFallbackTried = false;
let pickerCrumbPaths: Array<{ name: string; path: string }> = [];
let messageDialogResolve: ((result: boolean) => void) | null = null;
let messageDialogConfirmLabel = 'OK';
let superPackSeq = 0;
let superInfoSeq = 0;
let superInfoCopyTimer: number | null = null;
let imageUnpackBatchActive = false;

const SETTINGS_THEME_KEY = 'magickitchen.theme';
const SETTINGS_MOTION_KEY = 'magickitchen.reducedMotion';

function readStoredSetting(key: string, fallback: string): string {
  try {
    return localStorage.getItem(key) || fallback;
  } catch {
    return fallback;
  }
}

function writeStoredSetting(key: string, value: string) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Local storage can be unavailable in restricted browser contexts.
  }
}

function applySettings() {
  const theme = readStoredSetting(SETTINGS_THEME_KEY, 'amoled');
  const reducedMotion = readStoredSetting(SETTINGS_MOTION_KEY, 'false') === 'true';
  document.documentElement.dataset.theme = theme;
  document.documentElement.classList.toggle('reduced-motion', reducedMotion);

  const themeInputs = document.querySelectorAll<HTMLInputElement>('input[name="settings-theme"]');
  const motionToggle = els.settingsReducedMotion as HTMLInputElement | null;
  themeInputs.forEach((input) => {
    input.checked = input.value === theme;
  });
  if (motionToggle) motionToggle.checked = reducedMotion;
}

function setupSettings() {
  applySettings();
  document.querySelectorAll<HTMLInputElement>('input[name="settings-theme"]').forEach((input) => {
    input.addEventListener('change', () => {
      if (!input.checked) return;
      writeStoredSetting(SETTINGS_THEME_KEY, input.value);
      applySettings();
    });
  });
  (els.settingsReducedMotion as HTMLInputElement | null)?.addEventListener('change', (event) => {
    const enabled = (event.target as HTMLInputElement).checked;
    writeStoredSetting(SETTINGS_MOTION_KEY, String(enabled));
    applySettings();
  });
}

// ─── DOM Elements ─────────────────────────────────────────────────────
const els: Record<string, HTMLElement | null> = {
  viewProjects: document.getElementById('view-projects'),
  viewImages: document.getElementById('view-images'),
  pluginsList: document.getElementById('plugins-list'),
  pluginsProject: document.getElementById('plugins-project'),
  pluginsTargetHint: document.getElementById('plugins-target-hint'),
  pluginsNote: document.getElementById('plugins-note'),
  btnImportPlugin: document.getElementById('btn-import-plugin'),
  btnPluginsRefresh: document.getElementById('btn-plugins-refresh'),
  mainContent: document.querySelector<HTMLElement>('.main-content'),
  navTabs: document.querySelector('.nav-tabs'),
  projectsGrid: document.getElementById('projects-grid'),
  btnNewProject: document.getElementById('btn-new-project'),
  imagesList: document.getElementById('images-list'),
  btnBackProjects: document.getElementById('btn-back-projects'),
  btnImportImages: document.getElementById('btn-import-images'),
  btnImportFolder: document.getElementById('btn-import-folder'),
  btnChangeLocation: document.getElementById('btn-change-location'),
  imagesSelectionTools: document.getElementById('images-selection-tools'),
  imagesSelectionCount: document.getElementById('images-selection-count'),
  btnSelectAllImages: document.getElementById('btn-select-all-images'),
  btnUnpackSelectedImages: document.getElementById('btn-unpack-selected-images'),
  unpackSelectedLabel: document.getElementById('unpack-selected-label'),
  storageLabel: document.getElementById('storage-label'),
  storagePath: document.querySelector('.storage-path'),
  settingsKitchenPath: document.getElementById('settings-kitchen-path'),
  settingsReducedMotion: document.getElementById('settings-reduced-motion'),
  currentProjectName: document.getElementById('current-project-name'),
  progressContainer: document.getElementById('progress-container'),
  progressBar: document.getElementById('progress-bar'),
  progressLabel: document.getElementById('progress-label'),
  modalCreateProject: document.getElementById('modal-create-project'),
  inputProjectName: document.getElementById('input-project-name'),
  btnCancelProject: document.getElementById('btn-cancel-project'),
  btnConfirmProject: document.getElementById('btn-confirm-project'),
  modalDeleteProject: document.getElementById('modal-delete-project'),
  deleteProjectName: document.getElementById('delete-project-name'),
  deleteProjectPath: document.getElementById('delete-project-path'),
  btnCancelDeleteProject: document.getElementById('btn-cancel-delete-project'),
  btnConfirmDeleteProject: document.getElementById('btn-confirm-delete-project'),
  modalDeleteSection: document.getElementById('modal-delete-section'),
  deleteSectionName: document.getElementById('delete-section-name'),
  deleteSectionPath: document.getElementById('delete-section-path'),
  btnCancelDeleteSection: document.getElementById('btn-cancel-delete-section'),
  btnConfirmDeleteSection: document.getElementById('btn-confirm-delete-section'),
  modalPicker: document.getElementById('modal-picker'),
  pickerHeadIcon: document.getElementById('picker-head-icon'),
  pickerTitle: document.getElementById('picker-title'),
  pickerSubtitle: document.getElementById('picker-subtitle'),
  btnPickerClose: document.getElementById('btn-picker-close'),
  pickerPlaces: document.getElementById('picker-places'),
  btnPickerUp: document.getElementById('btn-picker-up'),
  pickerCrumbs: document.getElementById('picker-crumbs'),
  pickerSearch: document.getElementById('picker-search'),
  pickerFilter: document.getElementById('picker-filter'),
  pickerList: document.getElementById('picker-list'),
  pickerSelection: document.getElementById('picker-selection'),
  btnPickerCancel: document.getElementById('btn-picker-cancel'),
  btnPickerConfirm: document.getElementById('btn-picker-confirm'),
  modalMessage: document.getElementById('modal-message'),
  messageTitle: document.getElementById('message-title'),
  messageBody: document.getElementById('message-body'),
  btnMessageCancel: document.getElementById('btn-message-cancel'),
  btnMessageConfirm: document.getElementById('btn-message-confirm'),
  modalImageDetails: document.getElementById('modal-image-details'),
  modalImageTitle: document.getElementById('modal-image-title'),
  modalImageInfo: document.getElementById('modal-image-info'),
  btnCloseImage: document.getElementById('btn-close-image'),
  btnUnpackImage: document.getElementById('btn-unpack-image'),
  btnSuperExtractAll: document.getElementById('btn-super-extract-all'),
  btnSuperExtractSelected: document.getElementById('btn-super-extract-selected'),
  modalSuperPack: document.getElementById('modal-super-pack'),
  superPackProject: document.getElementById('super-pack-project'),
  superOutput: document.getElementById('super-output'),
  superLayout: document.getElementById('super-layout'),
  superPartitionType: document.getElementById('super-partition-type'),
  superGroupPreset: document.getElementById('super-group-preset'),
  superGroupCustom: document.getElementById('super-group-custom'),
  superSize: document.getElementById('super-size'),
  superSizeHint: document.getElementById('super-size-hint'),
  superSparse: document.getElementById('super-sparse'),
  superPartitionCount: document.getElementById('super-partition-count'),
  btnSuperSelectAll: document.getElementById('btn-super-select-all'),
  superPartitionList: document.getElementById('super-partition-list'),
  superPackNote: document.getElementById('super-pack-note'),
  btnCancelSuperPack: document.getElementById('btn-cancel-super-pack'),
  btnConfirmSuperPack: document.getElementById('btn-confirm-super-pack'),
  modalSuperInfo: document.getElementById('modal-super-info'),
  superInfoProject: document.getElementById('super-info-project'),
  superInfoImage: document.getElementById('super-info-image'),
  btnSuperInfoBrowse: document.getElementById('btn-super-info-browse'),
  superInfoPath: document.getElementById('super-info-path'),
  superInfoContent: document.getElementById('super-info-content'),
  btnSuperInfoClose: document.getElementById('btn-super-info-close'),
  btnSuperInfoCopy: document.getElementById('btn-super-info-copy'),
  modalPack: document.getElementById('modal-pack'),
  packModalTitle: document.getElementById('pack-modal-title'),
  packSingleInfo: document.getElementById('pack-single-info'),
  packBatchWrap: document.getElementById('pack-batch-wrap'),
  packBatchList: document.getElementById('pack-batch-list'),
  packOutputField: document.getElementById('pack-output-field'),
  packSectionName: document.getElementById('pack-section-name'),
  packSectionInfo: document.getElementById('pack-section-info'),
  packOutput: document.getElementById('pack-output'),
  packFormat: document.getElementById('pack-format'),
  packFormatTrigger: document.getElementById('pack-format-trigger'),
  packFormatValue: document.getElementById('pack-format-value'),
  packFormatMenu: document.getElementById('pack-format-menu'),
  packCompressLevelRow: document.getElementById('pack-compress-level-row'),
  packCompressLevel: document.getElementById('pack-compress-level'),
  packCompressLevelValue: document.getElementById('pack-compress-level-value'),
  packConfirmLabel: document.getElementById('pack-confirm-label'),
  btnCancelPack: document.getElementById('btn-cancel-pack'),
  btnConfirmPack: document.getElementById('btn-confirm-pack'),
  sectionsListWrap: document.getElementById('sections-list-wrap'),
  sectionsList: document.getElementById('sections-list'),
  sectionCount: document.getElementById('section-count'),
  sectionsSelectionTools: document.getElementById('sections-selection-tools'),
  sectionsSelectionCount: document.getElementById('sections-selection-count'),
  btnSelectAllSections: document.getElementById('btn-select-all-sections'),
  btnPackSelectedSections: document.getElementById('btn-pack-selected-sections'),
  packSelectedSectionsLabel: document.getElementById('pack-selected-sections-label'),
  payloadPanel: document.getElementById('payload-panel'),
  payloadDeleteRow: document.getElementById('payload-delete-row'),
  payloadDeleteAfterUnpack: document.getElementById('payload-delete-after-unpack'),
  partitionList: document.getElementById('partition-list'),
  partitionCount: document.getElementById('partition-count'),
  partitionSearch: document.getElementById('partition-search'),
  btnSelectAllPartitions: document.getElementById('btn-select-all-partitions'),
  btnExtractFiles: document.getElementById('btn-extract-files'),
  modalExtractFiles: document.getElementById('modal-extract-files'),
  extractImageName: document.getElementById('extract-image-name'),
  extractSearch: document.getElementById('extract-search'),
  extractCount: document.getElementById('extract-count'),
  extractList: document.getElementById('extract-list'),
  extractOutput: document.getElementById('extract-output'),
  btnExtractSelectAll: document.getElementById('btn-extract-select-all'),
  btnCancelExtract: document.getElementById('btn-cancel-extract'),
  btnConfirmExtract: document.getElementById('btn-confirm-extract'),
  explorerSection: document.getElementById('explorer-section'),
  toolsSelinuxToggle: document.getElementById('tool-group-selinux-toggle'),
  toolsSelinuxItems: document.getElementById('tool-group-selinux'),
  toolsSuperToggle: document.getElementById('tool-group-super-toggle'),
  toolsSuperItems: document.getElementById('tool-group-super'),
  selinuxOverlay: document.getElementById('selinux-overlay'),
  selinuxProject: document.getElementById('selinux-project'),
  selinuxSettingsOpen: document.getElementById('selinux-settings-open'),
  selinuxClose: document.getElementById('selinux-close'),
  selinuxPartitions: document.getElementById('selinux-partitions'),
  selinuxPartitionsEmpty: document.getElementById('selinux-partitions-empty'),
  selinuxPartitionsAll: document.getElementById('selinux-partitions-all'),
  selinuxRun: document.getElementById('selinux-run'),
  selinuxRunLabel: document.getElementById('selinux-run-label'),
  selinuxFix: document.getElementById('selinux-fix'),
  selinuxProgress: document.getElementById('selinux-progress'),
  selinuxProgressBar: document.getElementById('selinux-progress-bar'),
  selinuxProgressLabel: document.getElementById('selinux-progress-label'),
  selinuxStatus: document.getElementById('selinux-status'),
  selinuxResultMeta: document.getElementById('selinux-result-meta'),
  selinuxNotes: document.getElementById('selinux-notes'),
  selinuxTableWrap: document.getElementById('selinux-table-wrap'),
  selinuxTableBody: document.getElementById('selinux-table-body'),
  selinuxLogDetails: document.getElementById('selinux-log-details'),
  selinuxLog: document.getElementById('selinux-log'),
  modalSelinuxSettings: document.getElementById('modal-selinux-settings'),
  selinuxSettingStrict: document.getElementById('selinux-setting-strict'),
  selinuxSettingAllowPlat: document.getElementById('selinux-setting-allow-plat'),
  selinuxSettingLabels: document.getElementById('selinux-setting-labels'),
  selinuxSettingTools: document.getElementById('selinux-setting-tools'),
  selinuxToolsBrowse: document.getElementById('selinux-tools-browse'),
  selinuxSettingsNote: document.getElementById('selinux-settings-note'),
  selinuxSettingsCancel: document.getElementById('selinux-settings-cancel'),
  selinuxSettingsSave: document.getElementById('selinux-settings-save'),
  modalSelinuxFix: document.getElementById('modal-selinux-fix'),
  selinuxFixList: document.getElementById('selinux-fix-list'),
  selinuxFixDiff: document.getElementById('selinux-fix-diff'),
  selinuxFixStatus: document.getElementById('selinux-fix-status'),
  selinuxFixCancel: document.getElementById('selinux-fix-cancel'),
  selinuxFixApply: document.getElementById('selinux-fix-apply'),
  modalSelinuxApplied: document.getElementById('modal-selinux-applied'),
  selinuxAppliedList: document.getElementById('selinux-applied-list'),
  selinuxBackupPath: document.getElementById('selinux-backup-path'),
  selinuxAppliedStatus: document.getElementById('selinux-applied-status'),
  selinuxAppliedClose: document.getElementById('selinux-applied-close'),
  explorerSearch: document.getElementById('explorer-search'),
  explorerRefresh: document.getElementById('explorer-refresh'),
  explorerUp: document.getElementById('explorer-up'),
  explorerCrumbs: document.getElementById('explorer-crumbs'),
  explorerList: document.getElementById('explorer-list'),
  editorOverlay: document.getElementById('editor-overlay'),
  editorName: document.getElementById('editor-name'),
  editorPath: document.getElementById('editor-path'),
  editorState: document.getElementById('editor-state'),
  editorCode: document.getElementById('editor-code'),
  editorActiveLine: document.getElementById('editor-active-line'),
  editorGutter: document.getElementById('editor-gutter'),
  editorGutterNumbers: document.getElementById('editor-gutter-numbers'),
  editorGutterActive: document.getElementById('editor-gutter-active'),
  editorCaret: document.getElementById('editor-caret'),
  editorArea: document.getElementById('editor-area'),
  editorNote: document.getElementById('editor-note'),
  editorSave: document.getElementById('editor-save'),
  editorRevert: document.getElementById('editor-revert'),
  editorReset: document.getElementById('editor-reset'),
  editorOpen: document.getElementById('editor-open'),
  editorClose: document.getElementById('editor-close'),
  resourcesOverlay: document.getElementById('resources-overlay'),
  resourcesPath: document.getElementById('resources-path'),
  resourcesSearch: document.getElementById('resources-search'),
  resourcesCrumbs: document.getElementById('resources-crumbs'),
  resourcesList: document.getElementById('resources-list'),
  resourcesDetailTitle: document.getElementById('resources-detail-title'),
  resourcesDetailMeta: document.getElementById('resources-detail-meta'),
  resourcesValue: document.getElementById('resources-value'),
  resourcesState: document.getElementById('resources-state'),
  resourcesSave: document.getElementById('resources-save'),
  resourcesReset: document.getElementById('resources-reset'),
  resourcesBuild: document.getElementById('resources-build'),
  resourcesEntryName: document.getElementById('resources-entry-name'),
  resourcesAdd: document.getElementById('resources-add'),
  resourcesDelete: document.getElementById('resources-delete'),
  resourcesNote: document.getElementById('resources-note'),
  resourcesProgress: document.getElementById('resources-progress'),
  resourcesProgressBar: document.getElementById('resources-progress-bar'),
  resourcesClose: document.getElementById('resources-close'),
  editorFind: document.getElementById('editor-find'),
  findInput: document.getElementById('editor-find-input'),
  findCount: document.getElementById('editor-find-count'),
  findPrev: document.getElementById('editor-find-prev'),
  findNext: document.getElementById('editor-find-next'),
  findClose: document.getElementById('editor-find-close'),
  explorerContextMenu: document.getElementById('explorer-context-menu'),
  explorerContextHex: document.getElementById('explorer-context-hex'),
  hexOverlay: document.getElementById('hex-overlay'),
  hexName: document.getElementById('hex-name'),
  hexPath: document.getElementById('hex-path'),
  hexCaret: document.getElementById('hex-caret'),
  hexState: document.getElementById('hex-state'),
  hexClose: document.getElementById('hex-close'),
  hexGoto: document.getElementById('hex-goto'),
  hexSearchMode: document.getElementById('hex-search-mode'),
  hexSearchInput: document.getElementById('hex-search-input'),
  hexSearchCount: document.getElementById('hex-search-count'),
  hexViewport: document.getElementById('hex-viewport'),
  hexColumns: document.getElementById('hex-columns'),
  hexSpacer: document.getElementById('hex-spacer'),
  hexRows: document.getElementById('hex-rows'),
  hexEmpty: document.getElementById('hex-empty'),
  hexNote: document.getElementById('hex-note'),
  hexRevert: document.getElementById('hex-revert'),
  hexOpen: document.getElementById('hex-open'),
  hexSave: document.getElementById('hex-save'),
  explorerBuild: document.getElementById('explorer-build'),
  explorerDex: document.getElementById('explorer-dex'),
  modalApkDex: document.getElementById('modal-apk-dex'),
  apkDexName: document.getElementById('apk-dex-name'),
  apkToolNote: document.getElementById('apk-tool-note'),
  apkToolText: document.getElementById('apk-tool-text'),
  apkDexHint: document.getElementById('apk-dex-hint'),
  apkDexList: document.getElementById('apk-dex-list'),
  btnApkDexToggle: document.getElementById('btn-apk-dex-toggle'),
  btnApkTool: document.getElementById('btn-apk-tool'),
  btnCancelApkDex: document.getElementById('btn-cancel-apk-dex'),
  btnConfirmApkDex: document.getElementById('btn-confirm-apk-dex'),
  dexOverlay: document.getElementById('dex-overlay'),
  dexApkName: document.getElementById('dex-apk-name'),
  dexState: document.getElementById('dex-state'),
  dexTabs: document.getElementById('dex-tabs'),
  dexClassFilter: document.getElementById('dex-class-filter'),
  dexModeClasses: document.getElementById('dex-mode-classes'),
  dexModeNames: document.getElementById('dex-mode-names'),
  dexSearchCode: document.getElementById('dex-search-code'),
  dexClassMeta: document.getElementById('dex-class-meta'),
  dexClassList: document.getElementById('dex-class-list'),
  dexClassName: document.getElementById('dex-class-name'),
  dexClassPath: document.getElementById('dex-class-path'),
  dexCaret: document.getElementById('dex-caret'),
  dexMethodJump: document.getElementById('dex-method-jump'),
  dexFind: document.getElementById('dex-find'),
  dexFindInput: document.getElementById('dex-find-input'),
  dexFindCount: document.getElementById('dex-find-count'),
  dexFindPrev: document.getElementById('dex-find-prev'),
  dexFindNext: document.getElementById('dex-find-next'),
  dexFindClose: document.getElementById('dex-find-close'),
  dexActiveLine: document.getElementById('dex-active-line'),
  dexCode: document.getElementById('dex-code'),
  dexGutter: document.getElementById('dex-gutter'),
  dexGutterNumbers: document.getElementById('dex-gutter-numbers'),
  dexGutterActive: document.getElementById('dex-gutter-active'),
  dexArea: document.getElementById('dex-area'),
  dexNote: document.getElementById('dex-note'),
  dexSave: document.getElementById('dex-save'),
  dexBuild: document.getElementById('dex-build'),
  dexClose: document.getElementById('dex-close'),
  dexLoading: document.getElementById('dex-loading'),
  dexSpinner: document.getElementById('dex-spinner'),
  dexLoadingTitle: document.getElementById('dex-loading-title'),
  dexLoadingDesc: document.getElementById('dex-loading-desc'),
  dexLoadingProgress: document.getElementById('dex-loading-progress'),
  dexLoadingProgressBar: document.getElementById('dex-loading-progress-bar'),
  dexLoadingBackground: document.getElementById('dex-loading-background'),
  dexLoadingClose: document.getElementById('dex-loading-close'),
  resourcesBackground: document.getElementById('resources-background'),
  selinuxBackground: document.getElementById('selinux-background'),
  selinuxFixBackground: document.getElementById('selinux-fix-background'),
  taskDock: document.getElementById('task-dock'),
  taskDockPanel: document.getElementById('task-dock-panel'),
  taskDockClip: document.getElementById('task-dock-clip'),
  taskDockList: document.getElementById('task-dock-list'),
  taskDockSummary: document.getElementById('task-dock-summary'),
  taskDockClear: document.getElementById('task-dock-clear'),
  taskDockTab: document.getElementById('task-dock-tab'),
  taskDockBadge: document.getElementById('task-dock-badge'),
};

// ─── Sections (распакованные разделы) ────────────────────────────────
async function loadSections() {
  if (!state.currentProject) {
    state.sections = [];
    renderSections();
    return;
  }

  try {
    state.sections = await invoke('list_project_sections', {
      projectName: state.currentProject.name,
    }) || [];
  } catch (err) {
    console.error('Failed to load sections:', err);
    state.sections = [];
  }
  renderSections();
}

function updateSectionSelectionUi() {
  const sections = state.sections;
  const selectable = sections.filter((section: any) => !!section?.name);
  const selectedCount = selectable.filter((section: any) => state.sectionSelection.has(String(section.name))).length;

  els.sectionsSelectionTools?.classList.toggle('hidden', sections.length === 0);

  if (els.sectionsSelectionCount) {
    els.sectionsSelectionCount.textContent = selectedCount > 0 ? `${selectedCount} selected` : '';
    els.sectionsSelectionCount.classList.toggle('hidden', selectedCount === 0);
  }

  const selectAll = els.btnSelectAllSections as HTMLButtonElement | null;
  if (selectAll) {
    selectAll.disabled = selectable.length === 0;
    const allSelected = selectable.length > 0 && selectedCount === selectable.length;
    selectAll.textContent = allSelected ? 'Deselect all' : 'Select all';
  }

  const pack = els.btnPackSelectedSections as HTMLButtonElement | null;
  if (pack) pack.disabled = selectedCount === 0;
  if (els.packSelectedSectionsLabel) {
    els.packSelectedSectionsLabel.textContent = selectedCount > 0
      ? `Pack selected (${selectedCount})`
      : 'Pack selected';
  }
}

function renderSections() {
  const sections = state.sections;
  const validNames = new Set(sections.map((s: any) => String(s.name || '')));
  for (const selected of Array.from(state.sectionSelection)) {
    if (!validNames.has(selected)) state.sectionSelection.delete(selected);
  }
  els.sectionCount!.textContent = `${sections.length}`;

  if (sections.length === 0) {
    els.sectionsListWrap!.classList.add('hidden');
    updateSectionSelectionUi();
    return;
  }
  els.sectionsListWrap!.classList.remove('hidden');
  updateSectionSelectionUi();

  els.sectionsList!.innerHTML = sections.map((s: any) => {
    const selected = state.sectionSelection.has(String(s.name));
    const badges = [
      s.sourceFormat ? s.sourceFormat : 'no image',
      `${s.files} files`,
      formatSize(s.size),
    ];
    if (s.hasFsConfig) badges.push('fs_config');
    if (s.hasFileContexts) badges.push('file_contexts');

    return `
    <div class="image-item${selected ? ' selected' : ''}" data-name="${escapeHtml(s.name)}">
      <label class="image-select" title="Select for packing">
        <input
          type="checkbox"
          class="image-select-checkbox section-select-checkbox"
          data-section-select="${withTaskAttr(String(s.name))}"
          ${selected ? 'checked' : ''}
          aria-label="${withTaskAttr(`Select ${s.name}`)}"
        />
      </label>
      <div class="image-item-icon">
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
          <path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
        </svg>
      </div>
      <div class="image-item-info">
        <div class="image-item-name">${escapeHtml(s.name)}</div>
        <div class="image-item-meta">
          ${badges.map((b: string) => `<span class="image-item-format">${escapeHtml(b)}</span>`).join('')}
        </div>
      </div>
      <div class="image-item-actions">
        <button class="image-action-btn" data-action="open" title="Open folder">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"/>
            <circle cx="12" cy="12" r="3"/>
          </svg>
        </button>
        <button class="image-action-btn accent" data-action="pack" title="Pack into image">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="17 8 12 3 7 8"/>
            <line x1="12" y1="3" x2="12" y2="15"/>
          </svg>
        </button>
        <button class="image-action-btn danger" data-action="delete" title="Delete unpacked section">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="3 6 5 6 21 6"/>
            <path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"/>
          </svg>
        </button>
      </div>
    </div>
  `;
  }).join('');

  els.sectionsList!.querySelectorAll<HTMLInputElement>('.section-select-checkbox').forEach((box) => {
    box.addEventListener('click', (e) => e.stopPropagation());
    box.addEventListener('change', () => {
      const name = box.dataset.sectionSelect || '';
      if (!name) return;
      if (box.checked) state.sectionSelection.add(name);
      else state.sectionSelection.delete(name);
      box.closest('.image-item')?.classList.toggle('selected', box.checked);
      updateSectionSelectionUi();
    });
  });

  els.sectionsList!.querySelectorAll('.image-item').forEach((item) => {
    const name = (item as HTMLElement).dataset.name!;
    const section = state.sections.find((s: any) => s.name === name);

    item.querySelectorAll('.image-action-btn').forEach((btn) => {
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        const action = (btn as HTMLElement).dataset.action;
        if (action === 'pack') {
          openPackDialog(section);
        } else if (action === 'delete') {
          openDeleteSectionModal(section);
        } else {
          await invoke('open_image', { path: section.path }).catch((err) => alertError(err));
        }
      });
    });
  });
}

let packTargets: any[] = [];
let packFormatOpenOption = -1;

const PACK_FORMAT_LABELS: Record<string, string> = {
  ext4: 'ext4',
  sparse: 'Android sparse (ext4)',
  erofs: 'EROFS',
};

function getPackFormat(): string {
  return els.packFormat?.dataset.value || 'ext4';
}

function setPackFormat(format: string) {
  const value = PACK_FORMAT_LABELS[format] ? format : 'ext4';
  if (els.packFormat) els.packFormat.dataset.value = value;
  if (els.packFormatValue) els.packFormatValue.textContent = PACK_FORMAT_LABELS[value];
  els.packFormatMenu?.querySelectorAll<HTMLButtonElement>('.custom-select-option').forEach((option) => {
    const selected = option.dataset.value === value;
    option.classList.toggle('selected', selected);
    option.setAttribute('aria-selected', selected ? 'true' : 'false');
  });
  updatePackCompressionUi();
}

function setPackFormatFocus(index: number, scroll = true) {
  const menu = els.packFormatMenu;
  if (!menu) return;
  const options = Array.from(menu.querySelectorAll<HTMLButtonElement>('.custom-select-option'));
  if (options.length === 0) return;
  packFormatOpenOption = (index + options.length) % options.length;
  options.forEach((option, i) => option.classList.toggle('focused', i === packFormatOpenOption));
  if (scroll) options[packFormatOpenOption]?.scrollIntoView({ block: 'nearest' });
}

function openPackFormatMenu() {
  const root = els.packFormat;
  const trigger = els.packFormatTrigger;
  const menu = els.packFormatMenu;
  if (!root || !trigger || !menu) return;
  root.classList.add('open');
  trigger.setAttribute('aria-expanded', 'true');
  const options = Array.from(menu.querySelectorAll<HTMLButtonElement>('.custom-select-option'));
  const selected = options.findIndex((option) => option.dataset.value === getPackFormat());
  setPackFormatFocus(selected >= 0 ? selected : 0, false);
  root.classList.remove('open-up');
  const rect = menu.getBoundingClientRect();
  if (rect.bottom > window.innerHeight - 12 && rect.top > rect.height + 24) {
    root.classList.add('open-up');
  }
  options[packFormatOpenOption]?.scrollIntoView({ block: 'nearest' });
}

function closePackFormatMenu(returnFocus = false) {
  const root = els.packFormat;
  if (!root?.classList.contains('open')) return;
  root.classList.remove('open', 'open-up');
  els.packFormatTrigger?.setAttribute('aria-expanded', 'false');
  els.packFormatMenu?.querySelectorAll('.custom-select-option.focused').forEach((option) => {
    option.classList.remove('focused');
  });
  packFormatOpenOption = -1;
  if (returnFocus) els.packFormatTrigger?.focus();
}

function selectPackFormat(value: string) {
  setPackFormat(value);
  closePackFormatMenu(true);
}

function openPackDialog(target: any | any[]) {
  const sections = (Array.isArray(target) ? target : [target]).filter(Boolean);
  if (sections.length === 0) return;
  packTargets = sections;
  const batch = sections.length > 1;

  // По умолчанию собираем в тот же формат, из которого разделы распакованы;
  // если форматы разные, берём ext4 как общий вариант.
  const supported = ['ext4', 'sparse', 'erofs'];
  const formats = sections.map((section: any) => {
    const format = section.sourceFormat || 'ext4';
    return supported.includes(format) ? format : 'ext4';
  });
  const format = formats.every((value: string) => value === formats[0]) ? formats[0] : 'ext4';

  els.packModalTitle!.textContent = batch ? `Pack ${sections.length} sections` : 'Pack section';
  els.packSingleInfo!.classList.toggle('hidden', batch);
  els.packBatchWrap!.classList.toggle('hidden', !batch);
  els.packOutputField!.classList.toggle('hidden', batch);

  if (batch) {
    els.packBatchList!.innerHTML = sections.map((section: any) => `
      <div class="pack-batch-row">
        <span class="pack-batch-name">${escapeHtml(String(section.name || ''))}</span>
        <span class="pack-batch-output">${escapeHtml(String(section.name || ''))}.img</span>
      </div>
    `).join('');
    if (els.packConfirmLabel) els.packConfirmLabel.textContent = `Pack ${sections.length} sections`;
  } else {
    const section = sections[0];
    els.packSectionName!.textContent = section.name;
    els.packSectionInfo!.textContent = `${section.files} files · ${formatSize(section.size)}`;
    (els.packOutput as HTMLInputElement).value = `${section.name}.img`;
    if (els.packConfirmLabel) els.packConfirmLabel.textContent = 'Pack';
  }

  closePackFormatMenu();
  setPackFormat(format);

  els.modalPack!.classList.add('active');
}

let packSliderSpringTimer: number | null = null;

function triggerPackSliderSpring() {
  const slider = els.packCompressLevel as HTMLInputElement | null;
  if (!slider || slider.disabled) return;
  const badge = els.packCompressLevelValue;
  slider.classList.remove('is-springing');
  void slider.offsetWidth;
  slider.classList.add('is-springing');
  if (badge) {
    badge.classList.remove('bump');
    void badge.offsetWidth;
    badge.classList.add('bump');
  }
  if (packSliderSpringTimer !== null) window.clearTimeout(packSliderSpringTimer);
  packSliderSpringTimer = window.setTimeout(() => {
    slider.classList.remove('is-springing');
    badge?.classList.remove('bump');
    packSliderSpringTimer = null;
  }, 500);
}

function updatePackCompressionUi() {
  const format = getPackFormat();
  const isErofs = format === 'erofs';
  const level = els.packCompressLevel as HTMLInputElement | null;

  // EROFS всегда сжимается lz4hc — пользователь выбирает только уровень.
  els.packCompressLevelRow!.classList.toggle('hidden', !isErofs);

  if (level) {
    const value = Number(level.value);
    const min = Number(level.min || 0);
    const max = Number(level.max || 12);
    const fill = max > min ? ((value - min) / (max - min)) * 100 : 0;
    const control = level.closest('.pack-slider-control') as HTMLElement | null;
    control?.style.setProperty('--slider-fill', `${fill}%`);
    level.disabled = !isErofs;
    if (els.packCompressLevelValue) {
      els.packCompressLevelValue.textContent = String(value);
    }
  }
}

async function packSection() {
  const format = getPackFormat();
  const compressionLevel = format === 'erofs'
    ? Number((els.packCompressLevel as HTMLInputElement).value)
    : null;
  const targets = packTargets.slice();
  if (targets.length === 0) return;

  let jobs: Array<{ section: any; output: string }> = [];
  if (targets.length === 1) {
    const output = (els.packOutput as HTMLInputElement).value.trim();
    if (!output) {
      await uiAlert('Enter an output image name', 'Pack section');
      return;
    }
    jobs = [{ section: targets[0], output }];
  } else {
    jobs = targets.map((section: any) => ({
      section,
      output: `${section.name}.img`,
    }));
  }

  const button = els.btnConfirmPack as HTMLButtonElement;

  button.disabled = true;
  els.modalPack!.classList.remove('active');
  showProgress(true);

  const failures: string[] = [];
  const succeeded: string[] = [];

  try {
    for (let index = 0; index < jobs.length; index++) {
      const { section, output } = jobs[index];
      if (jobs.length > 1) setProgressLabel(`Packing ${index + 1}/${jobs.length}: ${output}`);
      try {
        await invoke('pack_section', {
          inputDir: section.path,
          outputName: output,
          format,
          compressionLevel,
        });
        succeeded.push(String(section.name));
      } catch (err) {
        if (isCancelledError(err)) break;
        console.error(`Failed to pack ${output}:`, err);
        failures.push(`${output}: ${errorText(err)}`);
      }
    }

    hideProgress();
    await loadImages();
    await loadSections();

    if (jobs.length > 1) {
      for (const name of succeeded) state.sectionSelection.delete(name);
      updateSectionSelectionUi();
    }

    if (failures.length > 0) {
      await uiAlert(`Some sections could not be packed:\n\n${failures.join('\n')}`, 'Pack failed');
    }
  } catch (err) {
    hideProgress();
    console.error('Failed to pack:', err);
    alertError(err);
  } finally {
    button.disabled = false;
    packTargets = [];
  }
}

// ─── Super Pack ───────────────────────────────────────────────────────

const SUPER_GROUP_PRESETS = [
  'qti_dynamic_partitions',
  'main',
  'mot_dp_group',
  'xiaomi_dynamic_partitions',
];
const SUPER_DEFAULT_SIZE = 8589934592;
const SUPER_LAYOUT_LABELS: Record<string, string> = {
  'a-only': 'A-only',
  ab: 'A/B',
  'virtual-ab': 'Virtual A/B',
};

function superLayoutLabel(layout: unknown): string {
  const key = String(layout || '').toLowerCase();
  return SUPER_LAYOUT_LABELS[key] || String(layout || '') || '—';
}

function setSuperPackNote(text: string, error = false) {
  if (!els.superPackNote) return;
  els.superPackNote.textContent = text;
  els.superPackNote.classList.toggle('error', error);
}

function updateSuperGroupUi() {
  if (!els.superGroupPreset || !els.superGroupCustom) return;
  const preset = (els.superGroupPreset as HTMLSelectElement).value;
  els.superGroupCustom.classList.toggle('hidden', preset !== '__custom__');
}

function superPackGroupName(): string {
  const preset = (els.superGroupPreset as HTMLSelectElement | null)?.value || '';
  if (preset === '__custom__') {
    return (els.superGroupCustom as HTMLInputElement | null)?.value.trim() || '';
  }
  return preset;
}

function updateSuperSizeHint() {
  if (!els.superSizeHint || !els.superSize) return;
  const size = Number((els.superSize as HTMLInputElement).value);
  if (!Number.isSafeInteger(size) || size <= 0) {
    els.superSizeHint.textContent = 'Enter the image size in bytes';
    return;
  }
  els.superSizeHint.textContent = `${formatSize(size)} · ${size.toLocaleString('en-US')} bytes`;
}

function updateSuperPackSelectionUi() {
  const candidates = state.superPack.candidates;
  const selected = state.superPack.selected;
  const count = candidates.filter((c: any) => selected.has(c.name)).length;

  if (els.superPartitionCount) {
    els.superPartitionCount.textContent = candidates.length
      ? `${count} of ${candidates.length} selected`
      : '0 selected';
  }
  if (els.btnSuperSelectAll) {
    const allSelected = candidates.length > 0 && count === candidates.length;
    els.btnSuperSelectAll.textContent = allSelected ? 'Deselect all' : 'Select all';
    (els.btnSuperSelectAll as HTMLButtonElement).disabled = candidates.length === 0;
  }
  if (els.btnConfirmSuperPack) {
    (els.btnConfirmSuperPack as HTMLButtonElement).disabled =
      state.superPack.loading || selected.size === 0;
  }
}

function renderSuperPartitionCandidates() {
  const candidates = state.superPack.candidates;
  const selected = state.superPack.selected;
  const list = els.superPartitionList;
  if (!list) return;

  if (state.superPack.loading) {
    list.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Loading project images…</span></div>`;
  } else if (candidates.length === 0) {
    list.innerHTML = `<div class="partition-item"><span class="partition-item-meta">No partition images found</span></div>`;
  } else {
    list.innerHTML = candidates.map((c: any) => `
      <label class="partition-item">
        <input type="checkbox" class="super-partition-checkbox" value="${escapeHtml(c.name)}" ${selected.has(c.name) ? 'checked' : ''} />
        <span class="partition-item-name">${escapeHtml(c.name)}</span>
        <span class="partition-item-meta">${formatSize(c.size)}${c.format ? ' · ' + escapeHtml(String(c.format)) : ''}</span>
      </label>
    `).join('');

    list.querySelectorAll<HTMLInputElement>('.super-partition-checkbox').forEach((box) => {
      box.addEventListener('change', () => {
        if (box.checked) selected.add(box.value);
        else selected.delete(box.value);
        updateSuperPackSelectionUi();
      });
    });
  }
  updateSuperPackSelectionUi();
}

function applySuperPackDefaults(metadata: any) {
  const output = els.superOutput as HTMLInputElement;
  output.value = 'super.img';

  const layout = ['a-only', 'ab', 'virtual-ab'].includes(metadata?.layout)
    ? metadata.layout
    : 'a-only';
  (els.superLayout as HTMLSelectElement).value = layout;

  (els.superPartitionType as HTMLSelectElement).value =
    metadata?.partitionType === 'none' ? 'none' : 'readonly';

  const group = typeof metadata?.groupName === 'string' && metadata.groupName.trim()
    ? metadata.groupName.trim()
    : 'qti_dynamic_partitions';
  const preset = els.superGroupPreset as HTMLSelectElement;
  const custom = els.superGroupCustom as HTMLInputElement;
  if (SUPER_GROUP_PRESETS.includes(group)) {
    preset.value = group;
    custom.value = '';
  } else {
    preset.value = '__custom__';
    custom.value = group;
  }
  updateSuperGroupUi();

  const size = Number(metadata?.size);
  (els.superSize as HTMLInputElement).value = String(
    Number.isFinite(size) && size > 0 ? Math.trunc(size) : SUPER_DEFAULT_SIZE,
  );
  updateSuperSizeHint();

  (els.superSparse as HTMLInputElement).checked =
    typeof metadata?.sparse === 'boolean' ? metadata.sparse : true;
}

function updateSuperPackInfoNote() {
  if (state.superPack.loading) return;
  const metadata = state.superPack.metadata;
  const candidates = state.superPack.candidates;
  const layout = (els.superLayout as HTMLSelectElement | null)?.value || 'a-only';
  const parts: string[] = [];

  if (metadata) {
    parts.push('Defaults loaded from config/super.json.');
    const candidateNames = new Set(candidates.map((c: any) => c.name));
    const missing = (Array.isArray(metadata.partitions) ? metadata.partitions : [])
      .map((p: any) => `${p.name}.img`)
      .filter((name: string) => !candidateNames.has(name));
    if (missing.length) parts.push(`Not in the project folder: ${missing.join(', ')}.`);
    if (!state.superPack.selected.size && candidates.length) {
      parts.push('Select partition images to pack.');
    }
  } else if (candidates.length) {
    parts.push('No saved Super metadata — starting from defaults. All partition images are selected.');
  } else {
    parts.push('No partition .img files found in the project folder.');
  }

  if (candidates.length && layout !== 'a-only') {
    parts.push('Un-suffixed images go to slot A (_a); use a _b suffix for slot B.');
  }
  setSuperPackNote(parts.join(' '), false);
}

async function openSuperPackDialog() {
  const project = state.currentProject;
  if (!project) {
    await uiAlert('Open a project first');
    return;
  }

  const seq = ++superPackSeq;
  state.superPack.loading = true;
  state.superPack.candidates = [];
  state.superPack.selected = new Set();
  state.superPack.metadata = null;

  els.superPackProject!.textContent = project.name || '';
  applySuperPackDefaults(null);
  setSuperPackNote('Loading project images…', false);
  renderSuperPartitionCandidates();
  els.modalSuperPack!.classList.add('active');

  try {
    const [metaResult, images] = await Promise.all([
      invoke<any>('load_super_metadata', { projectName: project.name })
        .then((value) => ({ ok: true as const, value }))
        .catch((error) => ({ ok: false as const, error })),
      invoke<any[]>('list_project_images', { projectName: project.name }),
    ]);
    if (seq !== superPackSeq) return;

    const metadata = metaResult.ok ? metaResult.value : null;
    const metadataError = metaResult.ok ? null : metaResult.error;
    const list = Array.isArray(images) ? images : [];

    state.superPack.loading = false;
    state.superPack.metadata = metadata;
    state.superPack.candidates = list.filter((img: any) => {
      const name = String(img?.name || '');
      const format = String(img?.format || '').toLowerCase();
      return name.toLowerCase().endsWith('.img') && format !== 'super' && format !== 'payload';
    });

    applySuperPackDefaults(metadata);

    const defaults = Array.isArray(metadata?.partitions) ? metadata.partitions : [];
    if (metadata) {
      const defaultFiles = new Set(defaults.map((p: any) => `${p.name}.img`));
      state.superPack.selected = new Set(
        state.superPack.candidates
          .map((c: any) => c.name)
          .filter((name: string) => defaultFiles.has(name)),
      );
    } else {
      state.superPack.selected = new Set(
        state.superPack.candidates.map((c: any) => c.name),
      );
    }

    renderSuperPartitionCandidates();
    if (metadataError) {
      setSuperPackNote(`Could not read config/super.json: ${errorText(metadataError)}`, true);
    } else {
      updateSuperPackInfoNote();
    }
  } catch (err) {
    if (seq !== superPackSeq) return;
    state.superPack.loading = false;
    state.superPack.candidates = [];
    state.superPack.selected = new Set();
    renderSuperPartitionCandidates();
    setSuperPackNote(errorText(err), true);
  }
}

function closeSuperPackDialog() {
  superPackSeq++;
  els.modalSuperPack?.classList.remove('active');
}

async function packSuper() {
  if (!state.currentProject) return;

  const outputName = (els.superOutput as HTMLInputElement).value.trim();
  const layout = (els.superLayout as HTMLSelectElement).value;
  const partitionType = (els.superPartitionType as HTMLSelectElement).value;
  const groupName = superPackGroupName();
  const size = Number((els.superSize as HTMLInputElement).value);
  const sparse = (els.superSparse as HTMLInputElement).checked;
  const partitions = state.superPack.candidates
    .map((c: any) => c.name)
    .filter((name: string) => state.superPack.selected.has(name));

  if (!outputName || outputName === '.' || outputName === '..'
    || outputName.includes('/') || outputName.includes('\\')) {
    setSuperPackNote('Output image must be a file name in the project folder', true);
    return;
  }
  if (partitions.length === 0) {
    setSuperPackNote('Select at least one partition image', true);
    return;
  }
  if (!Number.isSafeInteger(size) || size <= 0) {
    setSuperPackNote('Enter a valid Super size in bytes', true);
    return;
  }
  if (size % 4096 !== 0) {
    setSuperPackNote('Super size must be a multiple of 4096 bytes', true);
    return;
  }
  if (!groupName) {
    setSuperPackNote('Enter a group name', true);
    return;
  }
  const maxGroupLength = layout === 'a-only' ? 35 : 33;
  if (groupName.length > maxGroupLength) {
    setSuperPackNote(
      `Group name is too long (max ${maxGroupLength} characters for this layout)`,
      true,
    );
    return;
  }
  if (!/^[A-Za-z0-9_-]+$/.test(groupName)) {
    setSuperPackNote("Group name may only use letters, digits, '_' and '-'", true);
    return;
  }

  const button = els.btnConfirmSuperPack as HTMLButtonElement;
  button.disabled = true;
  els.modalSuperPack!.classList.remove('active');
  showProgress(true);

  try {
    const metadata = await invoke<any>('pack_super', {
      projectName: state.currentProject.name,
      outputName,
      size,
      layout,
      partitionType,
      groupName,
      partitions,
      sparse,
    });

    state.superMetadata = metadata || null;
    hideProgress();
    await loadImages();
  } catch (err) {
    hideProgress();
    setProgressLabel('');
    console.error('Failed to pack Super:', err);
    alertError(err);
  } finally {
    state.superPack.loading = false;
    updateSuperPackSelectionUi();
  }
}

// ─── Super info dumper ───────────────────────────────────────────────

async function copyTextToClipboard(text: string): Promise<void> {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return;
    } catch {
      // WebView может запретить Clipboard API — пробуем старый способ.
    }
  }
  const area = document.createElement('textarea');
  area.value = text;
  area.setAttribute('readonly', '');
  area.style.position = 'fixed';
  area.style.top = '-1000px';
  area.style.opacity = '0';
  document.body.appendChild(area);
  area.select();
  const copied = document.execCommand('copy');
  area.remove();
  if (!copied) throw new Error('Clipboard is unavailable');
}

function updateSuperInfoPicker() {
  const s = state.superInfo;
  const select = els.superInfoImage as HTMLSelectElement | null;
  if (!select) return;

  select.innerHTML = '';
  const add = (value: string, label: string) => {
    const option = document.createElement('option');
    option.value = value;
    option.textContent = label;
    select.appendChild(option);
  };

  const external = s.selectedPath
    && !s.images.some((img: any) => img.path === s.selectedPath)
    ? s.selectedPath
    : '';
  if (external) add(external, `${taskFileLabel(external)} (external)`);
  for (const img of s.images) {
    add(
      String(img.path),
      `${img.name} · ${formatSize(Number(img.size || 0))}`,
    );
  }
  if (!s.images.length && !external) {
    add('', state.currentProject ? 'No Super images in project' : 'No project open');
  }

  if (s.selectedPath && Array.from(select.options).some((opt) => opt.value === s.selectedPath)) {
    select.value = s.selectedPath;
  } else {
    select.selectedIndex = 0;
  }
  const hasChoices = Array.from(select.options).some((opt) => opt.value !== '');
  select.disabled = !hasChoices || (s.loading && !s.selectedPath);
}

function renderSuperInfo() {
  const s = state.superInfo;
  const pathEl = els.superInfoPath;
  if (pathEl) {
    pathEl.textContent = s.selectedPath || '';
    pathEl.title = s.selectedPath || '';
  }
  const copyBtn = els.btnSuperInfoCopy as HTMLButtonElement | null;
  if (copyBtn) copyBtn.disabled = s.loading || !s.info;

  const content = els.superInfoContent;
  if (!content) return;

  if (s.loading) {
    const text = s.selectedPath
      ? 'Reading Super metadata with lpdump…'
      : 'Scanning project images…';
    content.innerHTML = `<div class="super-info-status">${escapeHtml(text)}</div>`;
    return;
  }
  if (s.error) {
    content.innerHTML = `<div class="super-info-status error">${escapeHtml(s.error)}</div>`;
    return;
  }
  const info = s.info;
  if (!info) {
    const text = state.currentProject
      ? (s.images.length
        ? 'Select a Super image to dump its info.'
        : 'No Super images found in the project folder. Choose a .img file to inspect.')
      : 'Open a project or choose a .img file to inspect.';
    content.innerHTML = `<div class="super-info-status">${escapeHtml(text)}</div>`;
    return;
  }

  const meta = info.metadata || {};
  const partitions: any[] = Array.isArray(meta.partitions) ? meta.partitions : [];
  const totalPartitionSize = partitions.reduce(
    (sum: number, p: any) => sum + Number(p.size || 0),
    0,
  );
  const fileSize = Number(info.fileSize || 0);
  const size = Number(meta.size || 0);
  const metadataMax = Number(info.metadataMaxSize || 0);
  const blockSize = Number(info.logicalBlockSize || 0);
  const exact = (value: number) => `${value.toLocaleString('en-US')} bytes`;

  const cards: Array<[string, string]> = [
    ['Format', meta.sparse ? 'Super (Android Sparse)' : 'Super (raw)'],
    ['File size', `${formatSize(fileSize)} · ${exact(fileSize)}`],
    ['Super size', `${formatSize(size)} · ${exact(size)}`],
    ['Layout', superLayoutLabel(meta.layout)],
    ['Metadata version', String(info.metadataVersion || '—')],
    ['Metadata slots', String(meta.metadataSlots ?? '—')],
    ['Metadata max size', metadataMax ? `${formatSize(metadataMax)} · ${exact(metadataMax)}` : '—'],
    ['Logical block size', blockSize ? exact(blockSize) : '—'],
    ['Group', String(meta.groupName || 'default')],
    ['Attributes', String(meta.partitionType || 'none')],
    ['Header flags', info.virtualAb ? 'virtual_ab_device' : 'none'],
    ['Partitions', `${partitions.length} · ${formatSize(totalPartitionSize)}`],
  ];

  const rows = partitions.map((p: any) => {
    const partitionSize = Number(p.size || 0);
    const exactLine = partitionSize >= 1024
      ? `<span class="super-info-exact">${escapeHtml(exact(partitionSize))}</span>`
      : '';
    return `
      <tr>
        <td class="super-info-name">${escapeHtml(String(p.name || ''))}</td>
        <td class="super-info-size">
          <span>${escapeHtml(formatSize(partitionSize))}</span>
          ${exactLine}
        </td>
        <td class="super-info-group">${escapeHtml(String(p.groupName || 'default'))}</td>
        <td class="super-info-attr">${escapeHtml(String(p.attributes || 'none'))}</td>
      </tr>
    `;
  }).join('');

  const jsonBlock = info.lpdumpJson
    ? `
      <details class="super-info-raw">
        <summary>lpdump JSON</summary>
        <pre class="super-info-lpdump">${escapeHtml(String(info.lpdumpJson))}</pre>
      </details>`
    : '';

  content.innerHTML = `
    <div class="super-info-grid">
      ${cards.map(([label, value]) => `
        <div class="super-info-card">
          <span class="super-info-card-label">${escapeHtml(label)}</span>
          <span class="super-info-card-value">${escapeHtml(value)}</span>
        </div>
      `).join('')}
    </div>
    <div class="super-info-section-head">
      <span class="field-label">Logical partitions</span>
      <span class="super-info-section-meta">${partitions.length}</span>
    </div>
    ${partitions.length
      ? `<div class="super-info-table-wrap">
          <table class="super-info-table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Size</th>
                <th>Group</th>
                <th>Attributes</th>
              </tr>
            </thead>
            <tbody>${rows}</tbody>
          </table>
        </div>`
      : `<div class="super-info-status">No logical partitions.</div>`}
    <details class="super-info-raw" open>
      <summary>lpdump output</summary>
      <pre class="super-info-lpdump">${escapeHtml(String(info.lpdump || ''))}</pre>
    </details>
    ${jsonBlock}
  `;
}

async function loadSuperInfo(path: string) {
  if (!path) return;
  const s = state.superInfo;
  const seq = ++superInfoSeq;
  s.selectedPath = path;
  s.loading = true;
  s.error = '';
  s.info = null;
  updateSuperInfoPicker();
  renderSuperInfo();

  try {
    const info = await invoke<any>('dump_super_info', { path });
    if (seq !== superInfoSeq || !s.open) return;
    if (info) {
      s.info = info;
    } else {
      s.error = 'Super info dumper returned no data.';
    }
  } catch (err) {
    if (seq !== superInfoSeq || !s.open) return;
    s.error = errorText(err);
  } finally {
    if (seq === superInfoSeq && s.open) {
      s.loading = false;
      updateSuperInfoPicker();
      renderSuperInfo();
    }
  }
}

async function openSuperInfoDialog() {
  const s = state.superInfo;
  const project = state.currentProject;
  const seq = ++superInfoSeq;

  s.open = true;
  s.loading = false;
  s.images = [];
  s.selectedPath = '';
  s.info = null;
  s.error = '';
  if (superInfoCopyTimer !== null) {
    window.clearTimeout(superInfoCopyTimer);
    superInfoCopyTimer = null;
  }
  const copyLabel = els.btnSuperInfoCopy?.querySelector('span');
  if (copyLabel) copyLabel.textContent = 'Copy lpdump';

  els.superInfoProject!.textContent = project?.name || 'No project open';
  updateSuperInfoPicker();
  renderSuperInfo();
  els.modalSuperInfo!.classList.add('active');

  if (!project) return;

  s.loading = true;
  updateSuperInfoPicker();
  renderSuperInfo();

  try {
    const images = await invoke<any[]>('list_project_images', { projectName: project.name });
    if (seq !== superInfoSeq || !s.open) return;
    const list = Array.isArray(images) ? images : [];
    s.images = list.filter((img: any) => String(img?.format || '').toLowerCase() === 'super');
    s.loading = false;
    if (s.images.length) {
      await loadSuperInfo(String(s.images[0].path));
    } else {
      updateSuperInfoPicker();
      renderSuperInfo();
    }
  } catch (err) {
    if (seq !== superInfoSeq || !s.open) return;
    s.loading = false;
    s.images = [];
    s.error = `Could not load project images: ${errorText(err)}`;
    updateSuperInfoPicker();
    renderSuperInfo();
  }
}

function closeSuperInfoDialog() {
  superInfoSeq++;
  state.superInfo.open = false;
  state.superInfo.loading = false;
  els.modalSuperInfo?.classList.remove('active');
}

async function browseSuperInfoFile() {
  try {
    const picked = await openDialog({
      multiple: false,
      filters: [{ name: 'Super images', extensions: ['img', 'bin'] }],
    });
    const path = Array.isArray(picked) ? picked[0] : picked;
    if (path) await loadSuperInfo(String(path));
  } catch (err) {
    console.error('Failed to choose Super image:', err);
    state.superInfo.error = errorText(err);
    renderSuperInfo();
  }
}

async function copySuperInfoDump() {
  const info = state.superInfo.info;
  if (!info) return;
  const label = els.btnSuperInfoCopy?.querySelector('span');
  try {
    await copyTextToClipboard(String(info.lpdump || ''));
    if (label) {
      if (superInfoCopyTimer !== null) window.clearTimeout(superInfoCopyTimer);
      label.textContent = 'Copied';
      superInfoCopyTimer = window.setTimeout(() => {
        superInfoCopyTimer = null;
        if (label) label.textContent = 'Copy lpdump';
      }, 1600);
    }
  } catch (err) {
    console.error('Failed to copy Super dump:', err);
    await uiAlert('Could not copy lpdump output to the clipboard');
  }
}

// ─── Выборочная распаковка файлов ─────────────────────────────────────
// Образ на два гигабайта ради одного файла распаковывать целиком
// незачем: список содержимого читается прямо из образа, а выбранные
// пути вытаскиваются выборочно.

const FILE_PAGE = 500;

const TREE_DIR_ICON =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
  '<path d="M3.5 7.2A2.2 2.2 0 0 1 5.7 5h3.9c.62 0 1.21.26 1.63.72L12.5 7h5.8a2.2 2.2 0 0 1 2.2 2.2v7.6a2.2 2.2 0 0 1-2.2 2.2H5.7a2.2 2.2 0 0 1-2.2-2.2z" fill="currentColor" fill-opacity=".12"/>' +
  '<path d="M3.5 9.6h17" opacity=".5"/>' +
  '</svg>';

const TREE_FILE_ICON =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
  '<path d="M14 3H6.5A1.5 1.5 0 0 0 5 4.5v15A1.5 1.5 0 0 0 6.5 21h11a1.5 1.5 0 0 0 1.5-1.5V8z"/>' +
  '<polyline points="14 3 14 8 19 8"/>' +
  '<line x1="8.5" y1="12.5" x2="15.5" y2="12.5" opacity=".55"/>' +
  '<line x1="8.5" y1="16" x2="13.5" y2="16" opacity=".55"/>' +
  '</svg>';

async function openExtractDialog() {
  const image = state.selectedImage;
  if (!image) return;

  els.extractImageName!.textContent = image.path.split(/[\\/]/).pop() || 'Image';
  els.extractList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Reading image…</span></div>`;
  els.extractCount!.textContent = 'Reading…';
  (els.extractOutput as HTMLInputElement).value = unpackedDirFor(image.path);
  (els.extractSearch as HTMLInputElement).value = '';

  state.imageFiles = [];
  state.imageTree = new Map();
  state.selectedFiles = new Set();
  state.collapsedDirs = new Set();
  state.extractFilter = '';
  els.modalExtractFiles!.classList.add('active');

  try {
    const files = await invoke<any[]>('list_image_files', {
      path: image.path,
      prefix: '',
      limit: 5000,
    });
    state.imageFiles = files || [];
    state.imageTree = buildFileTree(state.imageFiles);
  } catch (err) {
    els.extractList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">${escapeHtml(errorText(err))}</span></div>`;
    return;
  }
  renderImageFiles();
}

/// Узел дерева содержимого образа.
interface FileNode {
  path: string;
  name: string;
  kind: string;
  size: number;
  children: Map<string, FileNode>;
}

/// Собирает дерево из плоского списка путей. Бэкенд отдаёт готовый
/// список, но проводник требует иерархии, а сортировать и фильтровать
/// удобнее по дереву.
function buildFileTree(files: any[]): Map<string, FileNode> {
  const roots = new Map<string, FileNode>();

  const ensureDir = (parts: string[]) => {
    let level = roots;
    let prefix = '';

    for (const part of parts) {
      prefix = prefix ? `${prefix}/${part}` : part;
      let node = level.get(part);
      if (!node) {
        node = { path: prefix, name: part, kind: 'dir', size: 0, children: new Map() };
        level.set(part, node);
      }
      level = node.children;
    }
    return level;
  };

  for (const file of files) {
    const parts = String(file.path).split('/').filter(Boolean);
    if (parts.length === 0) continue;

    // Последний компонент — сам файл (или папка, если она есть в списке).
    const level = parts.length > 1 ? ensureDir(parts.slice(0, -1)) : roots;
    const name = parts[parts.length - 1];

    const existing = level.get(name);
    const node: FileNode = existing || {
      path: String(file.path),
      name,
      kind: file.kind || 'file',
      size: file.size || 0,
      children: new Map(),
    };

    if (file.kind === 'dir' && !existing) {
      level.set(name, node);
      continue;
    }

    // Файл не может затенить папку, и наоборот.
    node.kind = file.kind || 'file';
    node.size = file.size || 0;
    level.set(name, node);
  }

  return roots;
}

/// Каталоги раньше файлов, внутри — по алфавиту: так список читается
/// как в проводнике, а не как выгрузка `find`.
function sortTree(nodes: Map<string, FileNode>): FileNode[] {
  return Array.from(nodes.values()).sort((a, b) => {
    const aDir = a.children.size > 0 || a.kind === 'dir';
    const bDir = b.children.size > 0 || b.kind === 'dir';
    if (aDir !== bDir) return aDir ? -1 : 1;
    return a.name.localeCompare(b.name);
  });
}

/// Разворачивает дерево в строки с отступом. Так проще рисовать и
/// прокручивать, чем вложенные узлы, и дешевле по DOM.
function flattenTree(nodes: FileNode[], collapsed: Set<string>, depth = 0, out: { node: FileNode; depth: number }[] = []) {
  for (const node of nodes) {
    out.push({ node, depth });
    if (node.children.size > 0 && !collapsed.has(node.path)) {
      flattenTree(sortTree(node.children), collapsed, depth + 1, out);
    }
  }
  return out;
}

function renderImageFiles(entering?: Set<string>) {
  const needle = (state.extractFilter || '').trim();
  const matched = state.imageFiles.filter((f: any) =>
    !needle || String(f.path).toLowerCase().includes(needle.toLowerCase()));

  els.extractCount!.textContent = needle
    ? `${matched.length} of ${state.imageFiles.length} entries`
    : `${state.imageFiles.length} entries`;

  if (state.imageFiles.length === 0) {
    els.extractList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Nothing to extract from this image</span></div>`;
    return;
  }

  if (matched.length === 0) {
    els.extractList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Nothing matches "${escapeHtml(needle)}"</span></div>`;
    els.btnExtractSelectAll!.textContent = 'Select all';
    return;
  }

  // Поиск раскрывает дерево целиком: иначе совпадение, спрятанное в
  // свёрнутой папке, не было бы видно. Без поиска состояние папок
  // накопленное пользователем и не сбрасывается.
  const searching = needle.length > 0;
  const collapsed = searching ? new Set<string>() : state.collapsedDirs;

  const rows = flattenTree(sortTree(Array.from(buildFileTree(matched).values())), collapsed);
  const capped = rows.slice(0, FILE_PAGE);

  if (rows.length > capped.length) {
    els.extractCount!.textContent =
      `${capped.length} of ${rows.length} rows shown — collapse folders`;
  }

  let enterIndex = 0;
  els.extractList!.innerHTML = capped.map(({ node, depth }) => {
    const isDir = node.children.size > 0 || node.kind === 'dir';
    const isCollapsed = collapsed.has(node.path);
    const checked = state.selectedFiles.has(node.path)
      || (isDir && subtreeSelected(node));
    const isEntering = entering !== undefined && !entering.has(node.path);
    const enterClass = isEntering ? ' tree-row-enter' : '';
    const enterStyle = isEntering ? `; --enter-index: ${Math.min(enterIndex++, 8)}` : '';

    return `
    <div class="tree-row${enterClass}" data-path="${escapeHtml(node.path)}" style="--depth: ${depth}${enterStyle}">
      <button class="tree-twisty${isDir ? '' : ' tree-twisty-empty'}${isDir && !isCollapsed ? ' tree-twisty-open' : ''}" data-toggle="${escapeHtml(node.path)}"
              ${isDir ? '' : 'disabled'} aria-expanded="${isDir ? String(!isCollapsed) : 'false'}" aria-label="${isCollapsed ? 'Expand' : 'Collapse'}">
        ${isDir ? '<svg class="tree-twisty-icon" width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="9 6 15 12 9 18"/></svg>' : ''}
      </button>
      <label class="tree-label">
        <input type="checkbox" class="file-checkbox" data-path="${escapeHtml(node.path)}" ${checked ? 'checked' : ''} />
        <span class="tree-name${isDir ? ' tree-name-dir' : ' tree-name-file'}">${isDir ? TREE_DIR_ICON : TREE_FILE_ICON}</span>
        <span class="tree-label-text">${escapeHtml(node.name)}</span>
      </label>
      <span class="tree-meta">${isDir ? '' : formatSize(node.size)}</span>
    </div>`;
  }).join('');

  const visibleNodes = capped.map((r) => r.node);
  const allSelected = visibleNodes.length > 0
    && visibleNodes.every((n) => isNodeSelected(n));
  els.btnExtractSelectAll!.textContent = allSelected ? 'Deselect all' : 'Select all';

  els.extractList!.querySelectorAll('.tree-twisty').forEach((btn) => {
    btn.addEventListener('click', (e) => {
      e.preventDefault();
      const path = (btn as HTMLElement).dataset.toggle!;
      // Запоминаем видимые строки до перерисовки: новые строки раскрытой
      // папки получат анимацию появления, остальные останутся на месте.
      const visibleBefore = new Set<string>(
        Array.from(els.extractList!.querySelectorAll<HTMLElement>('.tree-row[data-path]'))
          .map((row) => row.dataset.path || ''),
      );
      const expanding = collapsed.has(path);
      if (expanding) collapsed.delete(path);
      else collapsed.add(path);
      state.collapsedDirs = collapsed;
      renderImageFiles(expanding ? visibleBefore : undefined);
    });
  });

  els.extractList!.querySelectorAll('.file-checkbox').forEach((box) => {
    box.addEventListener('change', () => {
      setNodeSelected(box as HTMLInputElement, (box as HTMLInputElement).checked);
      renderImageFiles();
    });
  });
}

function subtreeSelected(node: FileNode): boolean {
  for (const child of node.children.values()) {
    if (!state.selectedFiles.has(child.path) && !subtreeSelected(child)) return false;
  }
  return true;
}

function isNodeSelected(node: FileNode): boolean {
  return state.selectedFiles.has(node.path) || (node.children.size > 0 && subtreeSelected(node));
}

function filteredImageFiles(): any[] {
  const needle = (state.extractFilter || '').trim().toLowerCase();
  if (!needle) return state.imageFiles;
  return state.imageFiles.filter((f: any) => String(f.path).toLowerCase().includes(needle));
}

/// Выбор папки отмечает всё её поддерево, но сами папки в список
/// запроса не идут: бэкенд сам развернёт их по содержимому.
function setNodeSelected(box: HTMLInputElement, checked: boolean) {
  const node = findNode(box.dataset.path!);
  if (node) setNodeSelectedState(node, checked);
}

function setNodeSelectedState(node: FileNode, checked: boolean) {
  if (checked) {
    if (node.children.size === 0) state.selectedFiles.add(node.path);
    for (const child of walkTree(node)) {
      if (child.children.size === 0) state.selectedFiles.add(child.path);
    }
  } else {
    state.selectedFiles.delete(node.path);
    for (const child of walkTree(node)) state.selectedFiles.delete(child.path);
  }
}

function walkTree(node: FileNode): FileNode[] {
  const out: FileNode[] = [];
  for (const child of node.children.values()) {
    out.push(child, ...walkTree(child));
  }
  return out;
}

/// Ищет узел по полному пути в дереве содержимого образа. Дерево строится
/// один раз при открытии диалога: пересобирать его на каждый клик по
/// чекбоксу на списке в пять тысяч строк было бы заметно тормозить.
function findNode(path: string): FileNode | null {
  const parts = path.split('/').filter(Boolean);
  let level = state.imageTree;

  for (const part of parts) {
    const node = level.get(part);
    if (!node) return null;
    if (part === parts[parts.length - 1]) return node;
    level = node.children;
  }
  return null;
}

async function extractSelectedFiles() {
  const image = state.selectedImage;
  if (!image) return;

  const output = (els.extractOutput as HTMLInputElement).value.trim();
  if (!output) {
    await uiAlert('Enter an output folder');
    return;
  }

  const paths = Array.from(state.selectedFiles);
  if (paths.length === 0) {
    await uiAlert('Select at least one file');
    return;
  }

  const button = els.btnConfirmExtract as HTMLButtonElement;
  button.disabled = true;
  els.modalExtractFiles!.classList.remove('active');
  showProgress(true);

  try {
    const result = await invoke<any>('extract_image_files', {
      path: image.path,
      outputDir: output,
      paths,
    });

    hideProgress();

    // Пути из запроса, которых в образе нет, показываем: иначе выглядит
    // так, будто распаковалось меньше, чем ожидалось, и непонятно почему.
    const missing: string[] = result?.missing || [];
    if (missing.length > 0) {
      const shown = missing.slice(0, 10).join('\n');
      await uiAlert(
        `Extracted ${result.extracted} files.\n\nNot found in the image:\n${shown}` +
          (missing.length > 10 ? `\n…and ${missing.length - 10} more` : ''),
      );
    }

    await loadImages();
    await loadSections();
  } catch (err) {
    hideProgress();
    setProgressLabel('');
    console.error('Failed to extract files:', err);
    alertError(err);
  } finally {
    button.disabled = false;
  }
}

// ─── Projects ─────────────────────────────────────────────────────────
async function loadKitchenPath() {
  try {
    state.kitchenPath = await invoke<string>('kitchen_folder') || '';
  } catch (err) {
    console.error('Failed to resolve kitchen folder:', err);
  }
}

async function loadProjects() {
  try {
    const projects = await invoke<any[]>('list_projects');
    if (!Array.isArray(projects)) throw new Error('Invalid project list');
    state.projects = projects;
    renderProjects();
  } catch (err) {
    console.error('Failed to load projects:', err);
  }
}

function renderProjects() {
  els.viewProjects?.classList.toggle('is-empty', state.projects.length === 0);
  if (state.projects.length === 0) {
    els.projectsGrid!.innerHTML = `
      <div class="empty-state">
        <svg class="empty-state-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1">
          <rect x="3" y="3" width="18" height="18" rx="2"/>
          <circle cx="8.5" cy="8.5" r="1.5"/>
          <path d="M21 15l-5-5L5 21"/>
        </svg>
        <div class="empty-state-title">No projects yet</div>
        <div class="empty-state-desc">Create your first project to get started</div>
      </div>
    `;
    return;
  }

  els.projectsGrid!.innerHTML = state.projects.map((p: any) => `
    <div class="project-card" data-name="${escapeHtml(p.name)}">
      <div class="project-card-header">
        <div class="project-icon">
          <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
            <path d="M3 9l9-7 9 7v11a2 2 0 01-2 2H5a2 2 0 01-2-2z"/>
            <polyline points="9 22 9 12 15 12 15 22"/>
          </svg>
        </div>
        <button class="btn btn-danger project-delete-btn" data-name="${escapeHtml(p.name)}" title="Delete project">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="3 6 5 6 21 6"/>
            <path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"/>
          </svg>
        </button>
      </div>
      <div class="project-name">${escapeHtml(p.name)}</div>
      <div class="project-path">${escapeHtml(p.path)}</div>
    </div>
  `).join('');

  document.querySelectorAll('.project-card').forEach((card) => {
    card.addEventListener('click', (e) => {
      if ((e.target as HTMLElement).closest('.project-delete-btn')) return;
      const name = (card as HTMLElement).dataset.name!;
      openProject(name);
    });
  });

  document.querySelectorAll('.project-delete-btn').forEach((btn) => {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const name = (btn as HTMLElement).dataset.name!;
      openDeleteProjectModal(name);
    });
  });
}

// ─── Plugins ──────────────────────────────────────────────────────────
let pluginsSeq = 0;

function formatPluginDate(value: unknown): string {
  if (typeof value !== 'string' || !value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return '';
  return date.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}

function renderPlugins() {
  const listEl = els.pluginsList;
  if (!listEl) return;
  const plugins = state.plugins;
  const projects: any[] = Array.isArray(state.projects) ? state.projects : [];
  const projectNames = new Set(projects.map((p: any) => String(p.name || '')));

  const select = els.pluginsProject as HTMLSelectElement | null;
  if (select) {
    const html = [
      `<option value="">${projects.length ? 'Select a project…' : 'No projects yet'}</option>`,
      ...projects.map((p: any) => {
        const name = String(p.name || '');
        const selected = name === plugins.selectedProject ? ' selected' : '';
        return `<option value="${withTaskAttr(name)}"${selected}>${escapeHtml(name)}</option>`;
      }),
    ].join('');
    if (select.innerHTML !== html) select.innerHTML = html;
    select.value = projectNames.has(plugins.selectedProject) ? plugins.selectedProject : '';
  }

  const hint = els.pluginsTargetHint;
  if (hint) {
    if (!projects.length) {
      hint.textContent = 'Create a project to apply plugins.';
    } else if (!plugins.selectedProject) {
      hint.textContent = 'Choose a project to apply plugins to.';
    } else if (plugins.loading) {
      hint.textContent = 'Checking unpacked sections…';
    } else if (plugins.sections.length) {
      hint.textContent = `Unpacked sections: ${plugins.sections.join(', ')}`;
    } else {
      hint.textContent = 'No unpacked sections yet — unpack an image first.';
    }
  }

  const noteEl = els.pluginsNote;
  if (noteEl) {
    const note = plugins.note;
    noteEl.classList.toggle('hidden', !note);
    noteEl.classList.toggle('error', !!note?.error);
    noteEl.classList.toggle('success', !!note && !note.error);
    noteEl.textContent = note?.text || '';
  }

  const importBtn = els.btnImportPlugin as HTMLButtonElement | null;
  if (importBtn) importBtn.disabled = plugins.busy;
  const refreshBtn = els.btnPluginsRefresh as HTMLButtonElement | null;
  if (refreshBtn) refreshBtn.disabled = plugins.busy || plugins.loading;

  if (plugins.loading && plugins.list.length === 0) {
    listEl.innerHTML = `
      <div class="empty-state">
        <svg class="empty-state-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1" aria-hidden="true">
          <polygon points="12 2 22 8.5 22 15.5 12 22 2 15.5 2 8.5"/>
          <path d="M12 8.5v7M8.5 11v3M15.5 11v3"/>
        </svg>
        <div class="empty-state-title">Loading plugins…</div>
        <div class="empty-state-desc">Scanning the plugin library.</div>
      </div>
    `;
    return;
  }

  if (plugins.list.length === 0) {
    listEl.innerHTML = `
      <div class="empty-state">
        <svg class="empty-state-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1" aria-hidden="true">
          <polygon points="12 2 22 8.5 22 15.5 12 22 2 15.5 2 8.5"/>
          <path d="M12 8.5v7M8.5 11v3M15.5 11v3"/>
        </svg>
        <div class="empty-state-title">No plugins in the library</div>
        <div class="empty-state-desc">Add a zip overlay with section folders like odm/ or vendor/, optional fs_config / file_contexts sidecars, or delete paths in plugin.json.</div>
      </div>
    `;
    return;
  }

  const sectionSet = new Set(plugins.sections);
  listEl.innerHTML = plugins.list.map((plugin: any) => {
    const id = String(plugin.id || '');
    const name = String(plugin.name || plugin.file || id);
    const description = String(plugin.description || '');
    const file = String(plugin.file || '');
    const sections: string[] = Array.isArray(plugin.sections)
      ? plugin.sections.map((section: any) => String(section))
      : [];
    const missing = sections.filter((section) => !sectionSet.has(section));
    const applied = !!plugin.applied;
    const busyHere = plugins.busy && plugins.busyId === id;
    const disabled = plugins.busy || busyHere || plugins.loading;

    const fileParts = [file, formatSize(Number(plugin.size) || 0)];
    if (plugin.version) fileParts.push(`v${plugin.version}`);
    if (plugin.author) fileParts.push(String(plugin.author));
    if (Number(plugin.totalBytes) > 0) {
      fileParts.push(`${formatSize(Number(plugin.totalBytes))} unpacked`);
    }
    const fileCount = Number(plugin.fileCount || 0);
    const deleteCount = Number(plugin.deleteCount || 0);
    const fsConfigEntries = Number(plugin.fsConfigEntries || 0);
    const fileContextEntries = Number(plugin.fileContextEntries || 0);
    const metaChips = [
      `<span class="plugin-chip">Sections <strong>${escapeHtml(sections.join(', ') || '—')}</strong></span>`,
    ];
    if (fileCount > 0) {
      metaChips.push(`<span class="plugin-chip"><strong>${fileCount.toLocaleString('en-US')}</strong> file${fileCount === 1 ? '' : 's'}</span>`);
    }
    if (deleteCount > 0) {
      metaChips.push(`<span class="plugin-chip"><strong>${deleteCount.toLocaleString('en-US')}</strong> delete target${deleteCount === 1 ? '' : 's'}</span>`);
    }
    if (fsConfigEntries > 0) {
      metaChips.push(`<span class="plugin-chip"><strong>${fsConfigEntries.toLocaleString('en-US')}</strong> fs_config</span>`);
    }
    if (fileContextEntries > 0) {
      metaChips.push(`<span class="plugin-chip"><strong>${fileContextEntries.toLocaleString('en-US')}</strong> file_contexts</span>`);
    }

    const appliedWhen = formatPluginDate(plugin.appliedAt);
    let status = '';
    let statusClass = 'plugin-status';
    if (applied) {
      status = `Applied to ${plugins.selectedProject}${appliedWhen ? ` · ${appliedWhen}` : ''}`;
      statusClass += ' applied';
    } else if (!plugins.selectedProject) {
      status = 'Select a project to apply.';
    } else if (plugins.loading) {
      status = 'Checking project sections…';
    } else if (sections.length === 0) {
      status = 'Plugin has no section targets.';
      statusClass += ' warn';
    } else if (missing.length > 0) {
      status = `Missing unpacked section${missing.length === 1 ? '' : 's'}: ${missing.join(', ')}`;
      statusClass += ' warn';
    } else {
      status = `Ready to apply to ${plugins.selectedProject}.`;
    }

    const canApply =
      !disabled && !!plugins.selectedProject && !applied && sections.length > 0 && missing.length === 0;
    const actionButton = applied
      ? `<button class="btn btn-ghost" type="button" data-plugin-action="unapply" data-plugin-id="${withTaskAttr(id)}" ${disabled ? 'disabled' : ''}>${busyHere ? 'Removing…' : 'Remove from project'}</button>`
      : `<button class="btn btn-accent" type="button" data-plugin-action="apply" data-plugin-id="${withTaskAttr(id)}" ${canApply ? '' : 'disabled'}>${busyHere ? 'Applying…' : 'Apply to project'}</button>`;
    const deleteDisabled = disabled || applied;
    const deleteTitle = applied
      ? 'Remove the plugin from the project first'
      : 'Delete from the plugin library';

    return `
      <article class="plugin-card${applied ? ' applied' : ''}" data-plugin-id="${withTaskAttr(id)}">
        <div class="plugin-head">
          <div class="plugin-icon" aria-hidden="true">
            <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
              <polygon points="12 2 22 8.5 22 15.5 12 22 2 15.5 2 8.5"/>
              <path d="M12 8.5v7M8.5 11v3M15.5 11v3"/>
            </svg>
          </div>
          <div class="plugin-title-wrap">
            <div class="plugin-name-row">
              <h2 class="plugin-name">${escapeHtml(name)}</h2>
              ${plugin.bundled ? '<span class="plugin-badge example">Example</span>' : ''}
              ${applied ? '<span class="plugin-badge applied">Applied</span>' : ''}
            </div>
            <div class="plugin-file">${escapeHtml(fileParts.join(' · '))}</div>
          </div>
        </div>
        ${description ? `<p class="plugin-desc">${escapeHtml(description)}</p>` : ''}
        <div class="plugin-meta">
          ${metaChips.join('')}
        </div>
        <div class="plugin-footer">
          <div class="${statusClass}">${escapeHtml(status)}</div>
          <div class="plugin-actions">
            ${actionButton}
            <button class="btn btn-ghost" type="button" data-plugin-action="delete" data-plugin-id="${withTaskAttr(id)}" title="${deleteTitle}" ${deleteDisabled ? 'disabled' : ''}>Delete</button>
          </div>
        </div>
      </article>
    `;
  }).join('');
}

async function refreshPlugins() {
  const project = state.plugins.selectedProject || '';
  const seq = ++pluginsSeq;
  state.plugins.loading = true;
  state.plugins.note = null;
  renderPlugins();
  try {
    const [plugins, sections] = await Promise.all([
      invoke<any[]>('list_plugins', { projectName: project || null }),
      project ? invoke<any[]>('list_project_sections', { projectName: project }) : Promise.resolve([]),
    ]);
    if (seq !== pluginsSeq) return;
    state.plugins.list = Array.isArray(plugins) ? plugins : [];
    state.plugins.sections = Array.isArray(sections)
      ? sections.map((section: any) => String(section?.name || '')).filter(Boolean)
      : [];
    state.plugins.loading = false;
    renderPlugins();
  } catch (err) {
    if (seq !== pluginsSeq) return;
    console.error('Failed to load plugins:', err);
    state.plugins.loading = false;
    state.plugins.list = [];
    state.plugins.sections = [];
    state.plugins.note = { text: errorText(err), error: true };
    renderPlugins();
  }
}

async function enterPluginsView() {
  await loadProjects();
  const names = (state.projects || []).map((p: any) => String(p.name || ''));
  if (!state.plugins.selectedProject || !names.includes(state.plugins.selectedProject)) {
    const current = state.currentProject?.name;
    state.plugins.selectedProject = current && names.includes(current) ? current : '';
  }
  renderPlugins();
  await refreshPlugins();
}

async function importPlugin() {
  if (!isTauri) {
    await uiAlert('Adding plugins is available in the desktop app.');
    return;
  }
  if (state.plugins.busy) return;
  const picked = await openDialog({
    multiple: false,
    directory: false,
    title: 'Add plugin archive',
    filters: [{ name: 'Plugin archive', extensions: ['zip'] }],
  });
  if (!picked) return;
  const path = Array.isArray(picked) ? picked[0] : picked;
  if (!path) return;

  state.plugins.busy = true;
  state.plugins.busyId = '';
  state.plugins.note = null;
  renderPlugins();
  try {
    const info = await invoke<any>('import_plugin', { path });
    state.plugins.busy = false;
    await refreshPlugins();
    state.plugins.note = {
      text: `Added "${info?.name || taskFileLabel(path)}" to the plugin library.`,
      error: false,
    };
    renderPlugins();
  } catch (err) {
    state.plugins.busy = false;
    state.plugins.note = null;
    if (isCancelledError(err)) {
      renderPlugins();
      void refreshPlugins();
      return;
    }
    console.error('Failed to add plugin:', err);
    state.plugins.note = { text: errorText(err), error: true };
    renderPlugins();
  }
}

async function applySelectedPlugin(pluginId: string) {
  const projectName = state.plugins.selectedProject;
  const plugin = state.plugins.list.find((item: any) => item.id === pluginId);
  if (!plugin || !projectName || state.plugins.busy) return;
  const sections = Array.isArray(plugin.sections) ? plugin.sections.join(', ') : '';
  const fileCount = Number(plugin.fileCount || 0);
  const deleteCount = Number(plugin.deleteCount || 0);
  const metadataCount =
    Number(plugin.fsConfigEntries || 0) + Number(plugin.fileContextEntries || 0);
  const actions: string[] = [];
  if (fileCount > 0) {
    actions.push(`Files in ${sections || 'the matching sections'} will be added or replaced`);
  }
  if (deleteCount > 0) {
    actions.push(
      `${deleteCount} selected path${deleteCount === 1 ? '' : 's'} will be moved to a plugin backup`,
    );
  }
  if (metadataCount > 0) {
    actions.push('fs_config / file_contexts metadata will be merged');
  }
  if (actions.length === 0) actions.push('The plugin metadata will be applied');
  if (
    !(await uiConfirm(
      `Apply "${plugin.name}" to project "${projectName}"?\n\n` +
        `${actions.join('; ')}.\n\n` +
        'You can remove the plugin later to restore the previous files.',
      { title: 'Apply plugin', confirmLabel: 'Apply' },
    ))
  ) {
    return;
  }

  state.plugins.busy = true;
  state.plugins.busyId = pluginId;
  state.plugins.note = null;
  renderPlugins();
  try {
    const result = await invoke<any>('apply_plugin', { projectName, pluginId });
    state.plugins.busy = false;
    state.plugins.busyId = '';
    await refreshPlugins();
    const added = Number(result?.filesAdded || 0);
    const replaced = Number(result?.filesReplaced || 0);
    const deleted = Number(result?.pathsDeleted || 0);
    const missing = Number(result?.pathsMissing || 0);
    const fsEntries = Number(result?.fsConfigEntries || 0);
    const contextEntries = Number(result?.fileContextEntries || 0);
    const summary: string[] = [];
    if (added || replaced) {
      summary.push(`${added} file${added === 1 ? '' : 's'} added, ${replaced} replaced`);
    }
    if (deleted || missing) {
      const parts: string[] = [];
      if (deleted) parts.push(`${deleted} path${deleted === 1 ? '' : 's'} deleted`);
      if (missing) parts.push(`${missing} path${missing === 1 ? '' : 's'} not present`);
      summary.push(parts.join(', '));
    }
    if (fsEntries || contextEntries) {
      summary.push(
        `merged ${fsEntries} fs_config and ${contextEntries} file_contexts entries`,
      );
    }
    if (summary.length === 0) summary.push('no changes');
    state.plugins.note = {
      text: `Applied "${result?.name || plugin.name}" to ${projectName}: ${summary.join('; ')}.`,
      error: false,
    };
    renderPlugins();
    if (state.currentProject?.name === projectName) {
      void loadSections();
    }
  } catch (err) {
    state.plugins.busy = false;
    state.plugins.busyId = '';
    state.plugins.note = null;
    if (isCancelledError(err)) {
      renderPlugins();
      void refreshPlugins();
      if (state.currentProject?.name === projectName) void loadSections();
      return;
    }
    console.error('Failed to apply plugin:', err);
    state.plugins.note = { text: errorText(err), error: true };
    renderPlugins();
  }
}

async function unapplySelectedPlugin(pluginId: string) {
  const projectName = state.plugins.selectedProject;
  const plugin = state.plugins.list.find((item: any) => item.id === pluginId);
  if (!plugin || !projectName || state.plugins.busy) return;
  if (
    !(await uiConfirm(
      `Remove "${plugin.name}" from project "${projectName}"?\n\n` +
        'Files added by the plugin will be deleted; replaced files and deleted paths will be restored from its backup.',
      { title: 'Remove plugin', confirmLabel: 'Remove', danger: true },
    ))
  ) {
    return;
  }

  state.plugins.busy = true;
  state.plugins.busyId = pluginId;
  state.plugins.note = null;
  renderPlugins();
  try {
    const result = await invoke<any>('unapply_plugin', { projectName, pluginId });
    state.plugins.busy = false;
    state.plugins.busyId = '';
    await refreshPlugins();
    const removed = Number(result?.filesRemoved || 0);
    const restored = Number(result?.filesRestored || 0);
    const pathsRestored = Number(result?.pathsRestored || 0);
    const summary: string[] = [];
    if (removed) summary.push(`${removed} added file${removed === 1 ? '' : 's'} deleted`);
    if (restored) summary.push(`${restored} replaced file${restored === 1 ? '' : 's'} restored`);
    if (pathsRestored) {
      summary.push(`${pathsRestored} deleted path${pathsRestored === 1 ? '' : 's'} restored`);
    }
    if (summary.length === 0) summary.push('no changes');
    state.plugins.note = {
      text: `Removed "${result?.name || plugin.name}" from ${projectName}: ${summary.join('; ')}.`,
      error: false,
    };
    renderPlugins();
    if (state.currentProject?.name === projectName) {
      void loadSections();
    }
  } catch (err) {
    state.plugins.busy = false;
    state.plugins.busyId = '';
    state.plugins.note = null;
    if (isCancelledError(err)) {
      renderPlugins();
      void refreshPlugins();
      if (state.currentProject?.name === projectName) void loadSections();
      return;
    }
    console.error('Failed to remove plugin:', err);
    state.plugins.note = { text: errorText(err), error: true };
    renderPlugins();
  }
}

async function deletePluginFromLibrary(pluginId: string) {
  const plugin = state.plugins.list.find((item: any) => item.id === pluginId);
  if (!plugin || state.plugins.busy || plugin.applied) return;
  if (
    !(await uiConfirm(
      `Delete plugin "${plugin.name}" from the library?\n\n${plugin.path || plugin.file || ''}`,
      { title: 'Delete plugin', confirmLabel: 'Delete', danger: true },
    ))
  ) {
    return;
  }

  state.plugins.busy = true;
  state.plugins.busyId = pluginId;
  state.plugins.note = null;
  renderPlugins();
  try {
    await invoke('delete_plugin', { pluginId });
    state.plugins.busy = false;
    state.plugins.busyId = '';
    await refreshPlugins();
    state.plugins.note = {
      text: `Deleted "${plugin.name}" from the plugin library.`,
      error: false,
    };
    renderPlugins();
  } catch (err) {
    state.plugins.busy = false;
    state.plugins.busyId = '';
    state.plugins.note = null;
    if (isCancelledError(err)) {
      renderPlugins();
      void refreshPlugins();
      return;
    }
    console.error('Failed to delete plugin:', err);
    state.plugins.note = { text: errorText(err), error: true };
    renderPlugins();
  }
}

async function createProject(name: string) {
  try {
    showProgress();
    const project = await invoke('create_project', { name });
    hideProgress();
    await loadProjects();
    return project;
  } catch (err) {
    hideProgress();
    throw err;
  }
}

async function openProject(name: string) {
  try {
    const project = await invoke('open_project', { name });
    state.currentProject = project;
    state.plugins.selectedProject = project.name;
    state.currentView = 'images';
    els.currentProjectName!.textContent = project.name;
    updateStorageLabel(project.path);
    resetExplorer();
    switchView('images');
    await loadImages();
  } catch (err) {
    console.error('Failed to open project:', err);
  }
}

function openDeleteProjectModal(name: string) {
  const project = state.projects.find((p: any) => p.name === name);
  if (!project) return;
  pendingDeleteProject = name;
  els.deleteProjectName!.textContent = project.name;
  els.deleteProjectPath!.textContent = project.path || '';
  els.modalDeleteProject!.classList.add('active');
  (els.btnCancelDeleteProject as HTMLButtonElement | null)?.focus();
}

function closeDeleteProjectModal() {
  pendingDeleteProject = null;
  els.modalDeleteProject!.classList.remove('active');
}

function openDeleteSectionModal(section: any) {
  if (!section || !state.currentProject) return;
  pendingDeleteSection = section;
  els.deleteSectionName!.textContent = String(section.name || '');
  els.deleteSectionPath!.textContent = String(section.path || '');
  els.modalDeleteSection!.classList.add('active');
  (els.btnCancelDeleteSection as HTMLButtonElement | null)?.focus();
}

function closeDeleteSectionModal() {
  pendingDeleteSection = null;
  els.modalDeleteSection!.classList.remove('active');
}

function pathInside(path: string | null | undefined, root: string | null | undefined): boolean {
  if (!path || !root) return false;
  const base = root.replace(/[\\/]+$/, '');
  if (!base) return false;
  return path === base || path.startsWith(`${base}/`) || path.startsWith(`${base}\\`);
}

/// Сбрасывает состояние редакторов и проводника, если удалённый раздел
/// был открыт: пути внутри него больше не существуют на диске.
function cleanupAfterSectionDeleted(section: any) {
  const root = String(section?.path || '');
  if (!root) return;

  const sectionPath = root.replace(/[\\/]+$/, '');
  state.explorerExtraSources = state.explorerExtraSources.filter(
    (source) => !pathInside(source.path, sectionPath),
  );

  if (state.explorerSection && pathInside(state.explorerSection.path, sectionPath)) {
    state.explorerSection = null;
    state.explorerPath = '';
    state.explorerEntries = [];
    state.explorerFilter = '';
    (els.explorerSearch as HTMLInputElement).value = '';
  }

  const editorInside = pathInside(state.editor.path, sectionPath)
    || (state.editor.xml && pathInside(state.editor.xml.apkPath, sectionPath));
  if (editorInside) {
    resetEditor();
  }

  const hexTarget = state.hex.target;
  if (hexTarget && pathInside(hexTarget.path, sectionPath)) {
    resetHexEditor();
  }

  if (state.dex.open && pathInside(state.dex.apkPath, sectionPath)) {
    resetDexEditor();
  }

  if (pathInside(state.resources.targetPath, sectionPath) || pathInside(state.resources.path, sectionPath)) {
    state.resources = emptyResourceState();
    els.resourcesOverlay?.classList.remove('active');
  }

  // Выделение в списке файлов и прочие временные состояния относятся к
  // разделу: после удаления их держать незачем.
  if (state.selectedImage && pathInside(state.selectedImage.path, sectionPath)) {
    state.selectedImage = null;
  }
}

async function deleteSection(section: any): Promise<boolean> {
  const projectName = state.currentProject?.name;
  if (!projectName || !section?.name) return false;
  try {
    await invoke('delete_section', {
      projectName,
      sectionName: String(section.name),
    });
    cleanupAfterSectionDeleted(section);
    await loadImages();
    await loadApks();
    await loadArsc();
    renderExplorer();
    if (state.currentView === 'plugins' && state.plugins.selectedProject === projectName) {
      void refreshPlugins();
    }
    return true;
  } catch (err) {
    console.error('Failed to delete section:', err);
    alertError(err);
    return false;
  }
}

async function deleteProject(name: string): Promise<boolean> {
  try {
    showProgress();
    await invoke('delete_project', { name });
    hideProgress();

    if (state.currentProject?.name === name) {
      state.currentProject = null;
      updateStorageLabel('');
      resetExplorer();
      switchView('projects');
    }
    await loadProjects();
    return true;
  } catch (err) {
    hideProgress();
    console.error('Failed to delete project:', err);
    alertError(err);
    return false;
  }
}

async function changeProjectLocation() {
  if (!state.currentProject) return;

  const currentPath: string = state.currentProject.path || '';

  try {
    const target = await pickDirectory('Select folder for this project', state.kitchenPath);
    if (!target) return;

    if (target === currentPath) {
      await uiAlert('The project is already in that folder');
      return;
    }

    if (!(await uiConfirm(`Move "${state.currentProject.name}" to:\n${target}?`, {
      title: 'Change location',
      confirmLabel: 'Move',
    }))) {
      return;
    }

    showProgress();
    const project = await invoke<any>('set_project_location', {
      name: state.currentProject.name,
      newParentDir: target,
    });
    hideProgress();

    state.currentProject = project;
    updateStorageLabel(project.path);
    await loadImages();
    await loadProjects();
  } catch (err) {
    hideProgress();
    alertError(err);
  }
}

function updateStorageLabel(path: string) {
  els.storageLabel!.textContent = path ? 'Project folder' : 'Projects stored in';
  els.storagePath!.textContent = path || state.kitchenPath;
  if (els.settingsKitchenPath) {
    els.settingsKitchenPath.textContent = state.kitchenPath || 'Unavailable';
    els.settingsKitchenPath.setAttribute('title', state.kitchenPath || '');
  }
}

// ─── Встроенный выбор файлов и папок ────────────────────────────────
// Единое собственное окно в стиле приложения вместо системных диалогов.
type PickerMode = 'file' | 'directory';

interface PickerEntry {
  name: string;
  path: string;
  isDir: boolean;
  size: number;
}

interface PickerPlace {
  name: string;
  path: string;
  kind: string;
}

interface PickerOptions {
  mode: PickerMode;
  title?: string;
  multiple?: boolean;
  extensions?: string[];
  defaultPath?: string;
}

interface FilePickerOptions {
  title?: string;
  multiple?: boolean;
  extensions?: string[];
  defaultPath?: string;
}

function pickerSvg(body: string, size = 16, strokeWidth = 1.6): string {
  return `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="${strokeWidth}" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${body}</svg>`;
}

const PICKER_ICONS = {
  folder: pickerSvg('<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>'),
  file: pickerSvg('<path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z"/><polyline points="14 2 14 8 20 8"/>'),
  check: pickerSvg('<polyline points="20 6 9 17 4 12"/>', 12, 3),
  chevron: pickerSvg('<polyline points="9 18 15 12 9 6"/>', 15, 2),
  alert: pickerSvg('<circle cx="12" cy="12" r="10"/><line x1="12" y1="8" x2="12" y2="12"/><line x1="12" y1="16" x2="12.01" y2="16"/>', 34, 1.5),
  emptyFolder: pickerSvg('<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>', 34, 1.4),
  emptySearch: pickerSvg('<circle cx="11" cy="11" r="7"/><line x1="21" y1="21" x2="16.65" y2="16.65"/>', 34, 1.5),
};

function pickerPlaceIcon(kind: string): string {
  if (kind === 'home') {
    return pickerSvg('<path d="M3 10.5L12 3l9 7.5"/><path d="M5 9.5V21h14V9.5"/>', 15, 1.7);
  }
  if (kind === 'kitchen') {
    return pickerSvg('<path d="M21 16V8a2 2 0 00-1-1.73l-7-4a2 2 0 00-2 0l-7 4A2 2 0 003 8v8a2 2 0 001 1.73l7 4a2 2 0 002 0l7-4A2 2 0 0021 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/>', 15, 1.6);
  }
  if (kind === 'root') {
    return pickerSvg('<line x1="22" y1="12" x2="2" y2="12"/><path d="M5.45 5.11L2 12v6a2 2 0 002 2h16a2 2 0 002-2v-6l-3.45-6.89A2 2 0 0016.76 4H7.24a2 2 0 00-1.79 1.11z"/><line x1="6" y1="16" x2="6.01" y2="16"/><line x1="10" y1="16" x2="10.01" y2="16"/>', 15, 1.6);
  }
  return PICKER_ICONS.folder;
}

function pickerAttr(text: string): string {
  return escapeHtml(text).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

async function openFolderPicker(title: string, defaultPath?: string): Promise<string | null> {
  const result = await openPicker({ mode: 'directory', title, defaultPath });
  return typeof result === 'string' ? result : null;
}

function openFilePicker(options: FilePickerOptions = {}): Promise<string | string[] | null> {
  return openPicker({
    mode: 'file',
    title: options.title,
    multiple: !!options.multiple,
    extensions: options.extensions,
    defaultPath: options.defaultPath,
  });
}

function pickerSubtitleText(): string {
  if (pickerMode === 'directory') return 'Open a folder, then choose it';
  return pickerMultiple ? 'Select one or more files' : 'Select a file';
}

function pickerLoadingHtml(): string {
  return '<div class="picker-loading"><div class="picker-spinner"></div><span>Loading…</span></div>';
}

function openPicker(options: PickerOptions): Promise<string | string[] | null> {
  if (pickerResolve) {
    const previous = pickerResolve;
    pickerResolve = null;
    previous(null);
  }

  pickerMode = options.mode;
  pickerMultiple = options.mode === 'file' && !!options.multiple;
  pickerExtensions = options.mode === 'file' && Array.isArray(options.extensions)
    ? options.extensions
        .map((ext) => String(ext || '').trim().replace(/^\.+/, ''))
        .filter(Boolean)
    : [];
  pickerSearch = '';
  pickerSelected = new Set<string>();
  pickerEntries = [];
  pickerBusy = true;
  pickerPath = '';
  pickerParent = '';
  pickerFallbackTried = false;
  pickerFallbackPath = state.currentProject?.path || state.kitchenPath || '/';
  pickerCrumbPaths = [];

  const search = els.pickerSearch as HTMLInputElement;
  search.value = '';
  search.placeholder = pickerMode === 'directory' ? 'Search folders' : 'Search this folder';

  els.pickerTitle!.textContent = options.title
    || (pickerMode === 'directory' ? 'Choose folder' : 'Choose file');
  els.pickerSubtitle!.textContent = pickerSubtitleText();
  els.pickerHeadIcon!.innerHTML = pickerMode === 'directory'
    ? PICKER_ICONS.folder
    : PICKER_ICONS.file;

  const labels = pickerExtensions.map((ext) => `.${ext}`);
  els.pickerFilter!.textContent = labels.join(', ');
  els.pickerFilter!.classList.toggle('hidden', labels.length === 0);
  els.pickerList!.innerHTML = pickerLoadingHtml();
  els.pickerCrumbs!.innerHTML = '';
  els.pickerSelection!.textContent = '';
  els.modalPicker!.classList.add('active');

  void loadPickerPlaces();

  const start = options.defaultPath || state.currentProject?.path || state.kitchenPath || '/';
  updatePickerUi();
  return new Promise((resolve) => {
    pickerResolve = resolve;
    void loadPickerDir(start);
  });
}

async function loadPickerPlaces() {
  const key = `${state.currentProject?.name || ''}|${state.kitchenPath || ''}`;
  if (pickerPlacesKey === key && pickerPlaces.length) {
    renderPickerPlaces();
    return;
  }
  try {
    const places = await invoke<PickerPlace[] | null>('picker_places', {
      projectName: state.currentProject?.name || null,
    });
    if (!Array.isArray(places)) return;
    pickerPlaces = places;
    pickerPlacesKey = key;
    if (els.modalPicker?.classList.contains('active')) renderPickerPlaces();
  } catch (err) {
    console.error('Failed to load picker places:', err);
  }
}

function renderPickerPlaces() {
  els.pickerPlaces!.innerHTML = pickerPlaces.map((place, index) => {
    const active = place.path === pickerPath ? ' active' : '';
    return `<button class="picker-place${active}" type="button" data-place-index="${index}" title="${pickerAttr(place.path)}">
      ${pickerPlaceIcon(place.kind)}
      <span>${escapeHtml(place.name)}</span>
    </button>`;
  }).join('');
}

function updatePickerPlacesActive() {
  els.pickerPlaces!.querySelectorAll<HTMLButtonElement>('.picker-place[data-place-index]').forEach((button) => {
    const place = pickerPlaces[Number(button.dataset.placeIndex)];
    button.classList.toggle('active', !!place && place.path === pickerPath);
  });
}

function buildPickerCrumbs(path: string): Array<{ name: string; path: string }> {
  const normalized = path.replace(/\\/g, '/');
  const driveMatch = normalized.match(/^[A-Za-z]:/);
  const isWindows = !!driveMatch;
  const drive = driveMatch ? driveMatch[0] : '';
  const root = isWindows ? `${drive}/` : '/';
  const parts = normalized.split('/').filter(Boolean);
  const crumbs = [{ name: isWindows ? drive : '/', path: root }];
  let current = root;
  for (const part of parts) {
    if (isWindows && part === drive) continue;
    current = current.endsWith('/') ? `${current}${part}` : `${current}/${part}`;
    crumbs.push({ name: part, path: current });
  }
  return crumbs;
}

function renderPickerCrumbs(path: string) {
  const crumbs = buildPickerCrumbs(path);
  pickerCrumbPaths = crumbs;
  els.pickerCrumbs!.innerHTML = crumbs.map((crumb, index) => {
    const current = index === crumbs.length - 1;
    const sep = index > 0 ? '<span class="picker-crumb-sep" aria-hidden="true">›</span>' : '';
    return `${sep}<button class="picker-crumb${current ? ' current' : ''}" type="button" data-crumb-index="${index}" title="${pickerAttr(crumb.path)}"${current ? ' aria-current="page"' : ''}>${escapeHtml(crumb.name)}</button>`;
  }).join('');
  els.pickerCrumbs!.scrollLeft = els.pickerCrumbs!.scrollWidth;
}

async function loadPickerDir(path: string) {
  const previousPath = pickerPath;
  const seq = ++pickerSeq;
  pickerBusy = true;
  pickerPath = '';
  pickerParent = '';
  pickerEntries = [];
  pickerSelected = new Set<string>();
  pickerSearch = '';
  (els.pickerSearch as HTMLInputElement).value = '';
  renderPickerCrumbs(path);
  els.pickerList!.innerHTML = pickerLoadingHtml();
  updatePickerUi();

  try {
    const result = await invoke<[string, PickerEntry[]] | null>('list_picker_entries', {
      path,
      extensions: pickerMode === 'file' && pickerExtensions.length ? pickerExtensions : null,
      foldersOnly: pickerMode === 'directory',
    });
    if (seq !== pickerSeq) return;
    if (!result || !Array.isArray(result[1])) throw new Error('Invalid folder list');

    const [parent, entries] = result;
    pickerPath = path;
    pickerParent = parent || '';
    pickerBusy = false;
    pickerEntries = entries;
    renderPickerCrumbs(path);
    renderPickerEntries(previousPath ? listEnterDirection(previousPath, path) : 'fade');
    updatePickerPlacesActive();
    updatePickerUi();
  } catch (err) {
    if (seq !== pickerSeq) return;
    if (!previousPath && !pickerFallbackTried && pickerFallbackPath && pickerFallbackPath !== path) {
      pickerFallbackTried = true;
      const fallback = pickerFallbackPath;
      pickerFallbackPath = '';
      await loadPickerDir(fallback);
      return;
    }
    pickerBusy = false;
    pickerPath = '';
    pickerParent = '';
    pickerEntries = [];
    pickerCrumbPaths = [];
    els.pickerCrumbs!.innerHTML = '';
    els.pickerList!.innerHTML = `<div class="picker-empty error">${PICKER_ICONS.alert}<span>${escapeHtml(errorText(err))}</span></div>`;
    animateListEnter(els.pickerList!, 'fade');
    updatePickerUi();
  }
}

function renderPickerEntries(direction?: ListEnterDirection | null) {
  const query = pickerSearch.trim().toLowerCase();
  const visible = pickerEntries
    .map((entry, index) => ({ entry, index }))
    .filter(({ entry }) => !query || entry.name.toLowerCase().includes(query));

  let html = '';
  if (visible.length === 0) {
    const message = query
      ? 'No matches in this folder'
      : pickerMode === 'directory'
        ? 'No subfolders'
        : pickerExtensions.length
          ? 'No matching files'
          : 'This folder is empty';
    const icon = query ? PICKER_ICONS.emptySearch : PICKER_ICONS.emptyFolder;
    html = `<div class="picker-empty">${icon}<span>${message}</span></div>`;
  } else {
    html = visible.map(({ entry, index }) => {
      if (entry.isDir) {
        return `<button class="picker-row" type="button" role="option" aria-selected="false" data-entry-index="${index}" title="${pickerAttr(entry.path)}">
          <span class="picker-row-icon folder">${PICKER_ICONS.folder}</span>
          <span class="picker-row-name">${escapeHtml(entry.name)}</span>
          <span class="picker-row-chevron">${PICKER_ICONS.chevron}</span>
        </button>`;
      }
      const selected = pickerSelected.has(entry.path);
      return `<button class="picker-row${selected ? ' selected' : ''}" type="button" role="option" aria-selected="${selected}" data-entry-index="${index}" title="${pickerAttr(entry.path)}">
        <span class="picker-row-icon">${PICKER_ICONS.file}</span>
        <span class="picker-row-name">${escapeHtml(entry.name)}</span>
        <span class="picker-row-meta">${formatSize(entry.size)}</span>
        <span class="picker-row-check" aria-hidden="true">${PICKER_ICONS.check}</span>
      </button>`;
    }).join('');
  }

  els.pickerList!.innerHTML = html;
  els.pickerList!.scrollTop = 0;
  if (direction) animateListEnter(els.pickerList!, direction);
}

function updatePickerSelectionRows() {
  els.pickerList!.querySelectorAll<HTMLButtonElement>('.picker-row[data-entry-index]').forEach((row) => {
    const entry = pickerEntries[Number(row.dataset.entryIndex)];
    if (!entry || entry.isDir) return;
    const selected = pickerSelected.has(entry.path);
    row.classList.toggle('selected', selected);
    row.setAttribute('aria-selected', selected ? 'true' : 'false');
  });
}

function updatePickerUi() {
  const confirm = els.btnPickerConfirm as HTMLButtonElement;
  const up = els.btnPickerUp as HTMLButtonElement;
  const search = els.pickerSearch as HTMLInputElement;
  const count = pickerSelected.size;

  up.disabled = pickerBusy || !pickerPath || !pickerParent || pickerParent === pickerPath;
  search.disabled = pickerBusy;

  if (pickerMode === 'directory') {
    confirm.disabled = pickerBusy || !pickerPath;
    confirm.textContent = 'Choose folder';
    els.pickerSelection!.textContent = pickerBusy
      ? 'Loading…'
      : (pickerPath || 'Select a folder');
    return;
  }

  confirm.disabled = pickerBusy || count === 0;
  confirm.textContent = pickerMultiple && count > 1 ? `Choose ${count} files` : 'Choose file';
  if (pickerBusy) {
    els.pickerSelection!.textContent = 'Loading…';
  } else if (pickerMultiple) {
    els.pickerSelection!.textContent = count ? `${count} selected` : 'Select one or more files';
  } else {
    els.pickerSelection!.textContent = count ? Array.from(pickerSelected)[0] : 'Select a file';
  }
}

function closePicker(accept = false) {
  pickerSeq++;
  els.modalPicker!.classList.remove('active');
  const resolve = pickerResolve;
  pickerResolve = null;
  pickerBusy = false;
  pickerCrumbPaths = [];
  if (!resolve) return;
  if (!accept) {
    resolve(null);
    return;
  }
  if (pickerMode === 'directory') {
    resolve(pickerPath || null);
    return;
  }
  const paths = Array.from(pickerSelected);
  if (paths.length === 0) {
    resolve(null);
    return;
  }
  resolve(pickerMultiple ? paths : paths[0]);
}

// ─── Images ───────────────────────────────────────────────────────────
/// `payload.bin` и `super.img` нельзя распаковать одной командой: сначала
/// нужно выбрать разделы внутри их окна, поэтому в пакетный выбор они не входят.
function imageCanBulkUnpack(img: any): boolean {
  const format = String(img?.format || '').toLowerCase();
  return format !== 'payload' && format !== 'super';
}

function updateImageSelectionUi() {
  const images: any[] = state.images;
  const selectable = images.filter(imageCanBulkUnpack);
  const selectedCount = selectable.filter((img: any) => state.imageSelection.has(img.path)).length;

  els.imagesSelectionTools?.classList.toggle('hidden', images.length === 0);

  const count = els.imagesSelectionCount;
  if (count) {
    count.textContent = selectedCount > 0 ? `${selectedCount} selected` : '';
    count.classList.toggle('hidden', selectedCount === 0);
  }

  const selectAll = els.btnSelectAllImages as HTMLButtonElement | null;
  if (selectAll) {
    selectAll.disabled = imageUnpackBatchActive || selectable.length === 0;
    const allSelected = selectable.length > 0 && selectedCount === selectable.length;
    selectAll.textContent = allSelected ? 'Deselect all' : 'Select all';
  }

  const unpack = els.btnUnpackSelectedImages as HTMLButtonElement | null;
  if (unpack) unpack.disabled = imageUnpackBatchActive || selectedCount === 0;
  if (els.unpackSelectedLabel) {
    els.unpackSelectedLabel.textContent = selectedCount > 0
      ? `Unpack selected (${selectedCount})`
      : 'Unpack selected';
  }

  els.imagesList?.querySelectorAll<HTMLElement>('.image-item[data-path]').forEach((item) => {
    const path = item.dataset.path || '';
    const selected = state.imageSelection.has(path);
    item.classList.toggle('selected', selected);
    const checkbox = item.querySelector<HTMLInputElement>('.image-select-checkbox');
    if (checkbox) checkbox.checked = selected;
  });
}

function toggleAllImageSelection() {
  if (imageUnpackBatchActive) return;
  const selectable = state.images.filter(imageCanBulkUnpack);
  if (!selectable.length) return;
  const allSelected = selectable.every((img: any) => state.imageSelection.has(img.path));
  if (allSelected) {
    for (const img of selectable) state.imageSelection.delete(img.path);
  } else {
    for (const img of selectable) state.imageSelection.add(img.path);
  }
  updateImageSelectionUi();
}

async function loadImages() {
  if (!state.currentProject) return;

  try {
    state.images = (await invoke('list_project_images', {
      projectName: state.currentProject.name,
    })) || [];
    const selectablePaths = new Set(
      state.images.filter(imageCanBulkUnpack).map((img: any) => String(img.path)),
    );
    for (const path of state.imageSelection) {
      if (!selectablePaths.has(path)) state.imageSelection.delete(path);
    }
    renderImages();
  } catch (err) {
    console.error('Failed to load images:', err);
  }

  await loadSections();
}

function renderImages() {
  if (state.images.length === 0) {
    els.imagesList!.innerHTML = `
      <div class="empty-state" role="status" aria-live="polite">
        <svg class="empty-state-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1">
          <rect x="3" y="3" width="18" height="18" rx="2"/>
          <circle cx="8.5" cy="8.5" r="1.5"/>
          <path d="M21 15l-5-5L5 21"/>
        </svg>
        <div class="empty-state-title">No images yet</div>
        <div class="empty-state-desc">Import an image or drop <span class="mono">payload.bin</span> / <span class="mono">.img</span> files into this project.</div>
      </div>
    `;
    updateImageSelectionUi();
    return;
  }

  els.imagesList!.innerHTML = state.images.map((img: any) => {
    const selectable = imageCanBulkUnpack(img);
    const selected = selectable && state.imageSelection.has(img.path);
    const selectTitle = selectable
      ? 'Select for unpacking'
      : 'Open this image to choose partitions';
    return `
    <div class="image-item${selected ? ' selected' : ''}" data-path="${withTaskAttr(String(img.path))}">
      <label class="image-select" title="${selectTitle}">
        <input
          type="checkbox"
          class="image-select-checkbox"
          data-image-select="${withTaskAttr(String(img.path))}"
          ${selected ? 'checked' : ''}
          ${selectable ? '' : 'disabled'}
          aria-label="${withTaskAttr(`Select ${img.name}`)}"
        />
      </label>
      <div class="image-item-icon">
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
          <rect x="3" y="3" width="18" height="18" rx="2"/>
          <circle cx="8.5" cy="8.5" r="1.5"/>
          <path d="M21 15l-5-5L5 21"/>
        </svg>
      </div>
      <div class="image-item-info">
        <div class="image-item-name">${escapeHtml(img.name)}</div>
        <div class="image-item-meta">
          <span class="image-item-format">${escapeHtml(img.format)}</span>
          <span class="image-item-size">${formatSize(img.size)}</span>
        </div>
      </div>
      <div class="image-item-actions">
        <button class="image-action-btn" data-action="open" title="Open">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"/>
            <circle cx="12" cy="12" r="3"/>
          </svg>
        </button>
        <button class="image-action-btn danger" data-action="delete" title="Delete">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="3 6 5 6 21 6"/>
            <path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"/>
          </svg>
        </button>
      </div>
    </div>
  `;
  }).join('');

  const imagesList = els.imagesList!;
  imagesList.querySelectorAll<HTMLElement>('.image-item').forEach((item) => {
    item.addEventListener('click', (e) => {
      if ((e.target as HTMLElement).closest('.image-action-btn, .image-select')) return;
      const path = item.dataset.path!;
      showImageDetails(path);
    });

    item.querySelectorAll<HTMLButtonElement>('.image-action-btn').forEach((btn) => {
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        const action = btn.dataset.action;
        const path = item.dataset.path!;

        if (action === 'open') {
          await openImageFile(path);
        } else if (action === 'delete') {
          await deleteImageFile(path);
        }
      });
    });
  });

  imagesList.querySelectorAll<HTMLInputElement>('.image-select-checkbox').forEach((box) => {
    box.addEventListener('click', (e) => e.stopPropagation());
    box.addEventListener('change', () => {
      const path = box.dataset.imageSelect || '';
      if (!path) return;
      if (box.checked) state.imageSelection.add(path);
      else state.imageSelection.delete(path);
      updateImageSelectionUi();
    });
  });

  updateImageSelectionUi();
}

async function showImageDetails(path: string) {
  try {
    const info = await invoke<any>('detect_image', { path });
    state.selectedImage = { path, ...info };
    state.payloadPartitions = [];
    state.selectedPartitions = new Set();
    state.partitionFilter = '';
    state.imageFiles = [];
    state.imageTree = new Map();
    state.selectedFiles = new Set();
    state.collapsedDirs = new Set();
    state.extractFilter = '';

    els.modalImageTitle!.textContent = path.split(/[\\/]/).pop() || 'Image';
    els.modalImageInfo!.innerHTML = `
      <div class="info-row">
        <span class="info-label">Format</span>
        <span class="info-value">${escapeHtml(info.format)}</span>
      </div>
      <div class="info-row">
        <span class="info-label">Size</span>
        <span class="info-value">${formatSize(info.size)}</span>
      </div>
    `;

    els.payloadPanel!.classList.add('hidden');
    els.payloadDeleteRow?.classList.add('hidden');
    if (els.payloadDeleteAfterUnpack) {
      (els.payloadDeleteAfterUnpack as HTMLInputElement).checked = false;
    }
    els.partitionList!.innerHTML = '';
    (els.partitionSearch as HTMLInputElement).value = '';

    // Выборочная выгрузка понимает только образы с файловой системой.
    // У `payload.bin` файловой системы нет — там сначала вытаскивают
    // разделы, и уже у них можно смотреть содержимое.
    const format = (info.format || '').toLowerCase();
    const isPayload = format === 'payload';
    const isSuper = format === 'super';
    const browsable = ['ext4', 'erofs', 'sparse'].includes(format);
    els.btnExtractFiles!.classList.toggle('hidden', !browsable);
    els.btnUnpackImage!.classList.toggle('hidden', isSuper);
    els.btnSuperExtractAll!.classList.toggle('hidden', !isSuper);
    els.btnSuperExtractSelected!.classList.toggle('hidden', !isSuper);
    (els.btnSuperExtractAll as HTMLButtonElement).disabled = true;
    (els.btnSuperExtractSelected as HTMLButtonElement).disabled = true;
    state.superMetadata = null;

    els.modalImageDetails!.classList.add('active');

    if (isPayload) {
      els.payloadDeleteRow?.classList.remove('hidden');
      await loadPayloadPartitions(path);
    } else if (isSuper) {
      await loadSuperPartitions(path);
    }
  } catch (err) {
    console.error('Failed to detect image:', err);
  }
}

async function loadSuperPartitions(path: string) {
  els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Reading Super metadata…</span></div>`;
  els.partitionCount!.textContent = 'Partitions';
  els.payloadPanel!.classList.remove('hidden');
  (els.partitionSearch as HTMLInputElement).value = '';

  try {
    const metadata = await invoke<any>('list_super_partitions', { path });
    if (state.selectedImage?.path !== path) return;
    state.superMetadata = metadata;
    state.payloadPartitions = Array.isArray(metadata?.partitions) ? metadata.partitions : [];
    state.partitionFilter = '';
    renderPartitions();
  } catch (err) {
    if (state.selectedImage?.path !== path) return;
    state.superMetadata = null;
    state.payloadPartitions = [];
    state.selectedPartitions = new Set();
    els.partitionCount!.textContent = 'Partitions';
    els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">${escapeHtml(errorText(err))}</span></div>`;
    updateSuperExtractButtons();
  }
}

async function loadPayloadPartitions(path: string) {
  els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Reading payload.bin…</span></div>`;
  els.payloadPanel!.classList.remove('hidden');
  (els.partitionSearch as HTMLInputElement).value = '';

  try {
    const partitions = await invoke<any[]>('list_payload_partitions', { path });
    state.payloadPartitions = partitions || [];
    state.partitionFilter = '';
    renderPartitions();
  } catch (err) {
    state.payloadPartitions = [];
    els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">${escapeHtml(errorText(err))}</span></div>`;
  }
}

/// Подстрока ищется в имени раздела без учёта регистра: в прошивках
/// смешиваются `vendor`, `VENDOR` и `Vendor`.
function matchesPartition(p: any, needle: string): boolean {
  if (!needle) return true;
  const name = String(p.name || '').toLowerCase();
  return name.includes(needle);
}

function updateSuperExtractButtons() {
  if ((state.selectedImage?.format || '').toLowerCase() !== 'super') return;
  const all = els.btnSuperExtractAll as HTMLButtonElement | null;
  const selected = els.btnSuperExtractSelected as HTMLButtonElement | null;
  if (!all || !selected) return;
  all.disabled = state.payloadPartitions.length === 0;
  selected.disabled = selectedPartitionNames().length === 0;
}

function partitionMetaLabel(p: any): string {
  const parts = [formatSize(p.size)];
  if (p.groupName) parts.push(escapeHtml(String(p.groupName)));
  if (p.attributes) parts.push(escapeHtml(String(p.attributes)));
  if (p.filesystemType && !p.groupName) parts.push(escapeHtml(String(p.filesystemType)));
  return parts.join(' · ');
}

function renderPartitions() {
  const partitions = state.payloadPartitions;
  const needle = (state.partitionFilter || '').trim().toLowerCase();
  const visible = partitions.filter((p: any) => matchesPartition(p, needle));
  updateSuperExtractButtons();

  els.partitionCount!.textContent = needle
    ? `${visible.length} of ${partitions.length} partitions`
    : `${partitions.length} partitions`;

  if (partitions.length === 0) {
    els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">No partitions found</span></div>`;
    return;
  }

  if (visible.length === 0) {
    els.partitionList!.innerHTML = `<div class="partition-item"><span class="partition-item-meta">Nothing matches "${escapeHtml(needle)}"</span></div>`;
    els.btnSelectAllPartitions!.textContent = 'Select all';
    return;
  }

  // Чекбоксы скрытых разделов сохраняют своё состояние: иначе поиск
  // сбрасывал бы отбор, сделанный до него.
  const chosen = new Set(state.selectedPartitions);
  els.partitionList!.innerHTML = visible.map((p: any) => `
    <label class="partition-item">
      <input type="checkbox" class="partition-checkbox" value="${escapeHtml(p.name)}" ${chosen.has(p.name) ? 'checked' : ''} />
      <span class="partition-item-name">${escapeHtml(p.name)}</span>
      <span class="partition-item-meta">${partitionMetaLabel(p)}</span>
    </label>
  `).join('');

  const allVisible = visible.every((p: any) => chosen.has(p.name));
  els.btnSelectAllPartitions!.textContent = allVisible ? 'Deselect all' : 'Select all';

  // Отбор храним отдельно от DOM: перерисовка при вводе в поиск не должна
  // терять выбор.
  els.partitionList!.querySelectorAll('.partition-checkbox').forEach((box) => {
    box.addEventListener('change', () => {
      const value = (box as HTMLInputElement).value;
      if ((box as HTMLInputElement).checked) state.selectedPartitions.add(value);
      else state.selectedPartitions.delete(value);

      const all = visible.every((p: any) => state.selectedPartitions.has(p.name));
      els.btnSelectAllPartitions!.textContent = all ? 'Deselect all' : 'Select all';
      updateSuperExtractButtons();
    });
  });
}

function selectedPartitionNames(): string[] {
  // Порядок как в манифесте: бэкенд разбирает список по именам, но
  // предсказуемый порядок удобнее в логе.
  return state.payloadPartitions
    .map((p: any) => p.name)
    .filter((name: string) => state.selectedPartitions.has(name));
}

/// Папка распакованного раздела: у образа `vendor.img` это `vendor`
/// рядом с ним, без суффикса `_unpacked`.
function unpackedDirFor(path: string): string {
  const dir = path.replace(/[\\/][^\\/]+$/, '');
  const base = path.slice(dir.length + 1).replace(/\.img$/i, '') || 'image';
  return dir ? dir + '/' + base : base;
}

async function unpackImage(path: string) {
  if (imageUnpackBatchActive && state.imageSelection.has(path)) {
    await uiAlert('This image is already being unpacked');
    return;
  }
  const isPayload = (state.selectedImage?.format || '').toLowerCase() === 'payload';
  const button = els.btnUnpackImage as HTMLButtonElement;

  if (isPayload && selectedPartitionNames().length === 0) {
    await uiAlert('Select at least one partition');
    return;
  }

  // Модалка закрывается сразу, распаковка идёт в фоне под прогресс-баром.
  button.disabled = true;
  els.modalImageDetails!.classList.remove('active');

  try {
    if (isPayload) {
      const partitions = selectedPartitionNames();
      const outputDir = path.replace(/[\\/][^\\/]+$/, '') || '.';
      const payloadName = taskFileLabel(path);
      const partitionSizes = new Map<string, number>(
        state.payloadPartitions.map((p: any) => [String(p.name), Number(p.size) || 0]),
      );

      // По отдельной задаче на каждый выбранный раздел: бэкенд распаковывает
      // их параллельно, а в доке задач у каждого файла свой прогресс.
      const partitionTasks = isTauri
        ? partitions.map((name: string) => {
            const size = partitionSizes.get(name) || 0;
            const detail = size > 0 ? `${payloadName} · ${formatSize(size)}` : payloadName;
            const task = addKitchenTask({
              title: `Extract ${name}.img`,
              detail,
              event: 'payload',
              stage: 'Queued',
              progress: 0,
              cancellable: true,
            });
            return { name, id: task.id };
          })
        : [];
      const taskIds = partitionTasks.map((t) => t.id);
      const partitionTaskIds = Object.fromEntries(
        partitionTasks.map((t) => [t.name, t.id]),
      );
      const deletePayload = !!(els.payloadDeleteAfterUnpack as HTMLInputElement | null)?.checked;

      showProgress(true);
      setProgressLabel(
        partitions.length === 1
          ? `Extracting ${partitions[0]}.img`
          : `Extracting ${partitions.length} partitions`,
      );
      await invoke(
        'extract_payload',
        { path, partitions, outputDir, partitionTaskIds, deletePayload },
        {
          skipTask: true,
          onSettled: (ok, result) => {
            if (ok) {
              for (const id of taskIds) {
                const task = state.tasks.find((t) => t.id === id);
                if (task?.status === 'running') finishKitchenTask(id);
              }
              return;
            }
            const failure = errorText(result);
            const cancelled = isCancelledError(result);
            // События разделов приходят из бэкенда чуть раньше ответа
            // команды; даём им дойти и закрываем только зависшие задачи.
            window.setTimeout(() => {
              for (const id of taskIds) {
                const task = state.tasks.find((t) => t.id === id);
                if (task?.status !== 'running') continue;
                if (cancelled) markKitchenTaskCancelled(id);
                else failKitchenTask(id, failure);
              }
            }, 0);
          },
        },
      );
    } else {
      const outputDir = unpackedDirFor(path);
      showProgress();
      await invoke('unpack_image', { path, outputDir });
    }

    hideProgress();
    await loadImages();
  } catch (err) {
    hideProgress();
    if (isCancelledError(err)) {
      // Отменённая распаковка могла оставить уже созданные разделы или
      // частичные файлы — обновляем списки, чтобы интерфейс не врал.
      await loadImages();
      return;
    }
    console.error('Failed to unpack:', err);
    alertError(err);
  } finally {
    button.disabled = false;
  }
}

async function unpackSelectedImages() {
  if (imageUnpackBatchActive) return;
  const paths: string[] = state.images
    .filter((img: any) => imageCanBulkUnpack(img) && state.imageSelection.has(img.path))
    .map((img: any) => String(img.path));
  if (paths.length === 0) return;

  imageUnpackBatchActive = true;
  updateImageSelectionUi();
  showProgress();
  setProgressLabel(
    paths.length === 1
      ? `Unpacking ${taskFileLabel(paths[0])}`
      : `Unpacking ${paths.length} images`,
  );

  try {
    // Каждый образ — отдельная фоновая задача: в доке задач виден свой
    // спиннер и кнопка Cancel, а бэкенд распаковывает их параллельно.
    const results = await Promise.allSettled(
      paths.map((path) => invoke('unpack_image', { path, outputDir: unpackedDirFor(path) })),
    );

    const failures: Array<{ path: string; error: unknown }> = [];
    results.forEach((result, index) => {
      if (result.status === 'fulfilled') {
        state.imageSelection.delete(paths[index]);
      } else if (!isCancelledError(result.reason)) {
        failures.push({ path: paths[index], error: result.reason });
      }
    });

    if (failures.length > 0) {
      const lines = failures.map(
        ({ path, error }) => `${taskFileLabel(path)}: ${errorText(error)}`,
      );
      await uiAlert(`Some images could not be unpacked:\n\n${lines.join('\n')}`);
    }
  } catch (err) {
    console.error('Failed to unpack selected images:', err);
    alertError(err);
  } finally {
    imageUnpackBatchActive = false;
    hideProgress();
    await loadImages();
  }
}

async function extractSuperPartitions(extractAll: boolean) {
  const image = state.selectedImage;
  if (!image || (image.format || '').toLowerCase() !== 'super') return;

  const partitions = extractAll
    ? state.payloadPartitions.map((p: any) => p.name)
    : selectedPartitionNames();
  if (partitions.length === 0) {
    await uiAlert(extractAll ? 'No partitions found in this Super image' : 'Select at least one partition');
    return;
  }

  const path = image.path;
  const outputDir = path.replace(/[\\/][^\\/]+$/, '') || '.';
  els.modalImageDetails!.classList.remove('active');
  showProgress(true);

  try {
    const metadata = await invoke<any>('extract_super_partitions', {
      path,
      partitions,
      outputDir,
    });
    state.superMetadata = metadata || null;
    hideProgress();
    await loadImages();
  } catch (err) {
    hideProgress();
    setProgressLabel('');
    if (isCancelledError(err)) {
      await loadImages();
      return;
    }
    console.error('Failed to extract Super partitions:', err);
    alertError(err);
  }
}

async function importImages() {
  try {
    const selected = await openDialog({
      title: 'Import images',
      multiple: true,
      filters: [{ name: 'Images, apk and resources', extensions: ['img', 'bin', 'apk', 'arsc'] }],
    });

    if (!selected || !state.currentProject) return;

    showProgress();
    const files = Array.isArray(selected) ? selected : [selected];
    await invoke('import_images', {
      projectName: state.currentProject.name,
      sources: files,
    });
    await loadImages();
  } catch (err) {
    if (isCancelledError(err)) await loadImages();
    else {
      console.error('Failed to import images:', err);
      alertError(err);
    }
  } finally {
    hideProgress();
  }
}

async function importFolder() {
  if (!state.currentProject) return;
  const folder = await pickDirectory('Import folder', state.currentProject.path);
  if (!folder) return;

  showProgress();
  try {
    await invoke('import_images', {
      projectName: state.currentProject.name,
      sources: [folder],
    });
    await loadImages();
  } catch (err) {
    if (isCancelledError(err)) await loadImages();
    else {
      console.error('Failed to import folder:', err);
      alertError(err);
    }
  } finally {
    hideProgress();
  }
}

async function openImageFile(path: string) {
  try {
    await invoke('open_image', { path });
  } catch (err) {
    console.error('Failed to open image:', err);
  }
}

async function deleteImageFile(path: string) {
  if (!(await uiConfirm('Are you sure you want to delete this image?', {
    title: 'Delete image',
    confirmLabel: 'Delete',
    danger: true,
  }))) return;

  try {
    await invoke('delete_image', { path });
    await loadImages();
  } catch (err) {
    console.error('Failed to delete image:', err);
  }
}

// ─── Explorer ─────────────────────────────────────────────────────────
// Проводник ходит по распакованным папкам разделов: файлы уже лежат на
// диске, поэтому список содержимого и правка текста ничего не стоят.
// Встроенный редактор берёт только текст — всё остальное открывается
// внешней программой, как и раньше по кнопке «глаз».

const ICON_FOLDER =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/></svg>';

const ICON_FILE =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>';

const ICON_TEXT =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="8" y1="13" x2="15" y2="13"/><line x1="8" y1="17" x2="13" y2="17"/></svg>';

const ICON_XML =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z"/><polyline points="14 2 14 8 20 8"/><path d="M9 13l-2 2 2 2M15 13l2 2-2 2"/></svg>';

const ICON_LINK =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M10 13a5 5 0 007.5.5l3-3a5 5 0 00-7-7l-1.7 1.7"/><path d="M14 11a5 5 0 00-7.5-.5l-3 3a5 5 0 007 7l1.7-1.7"/></svg>';

const ICON_DEX =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z"/><polyline points="14 2 14 8 20 8"/><path d="M8 13h4M8 17h6"/></svg>';

const ICON_ARSC =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><rect x="3" y="3" width="18" height="18" rx="2"/><path d="M3 9h18M9 9v12"/></svg>';

const ICON_RESOURCE =
  '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M4 4h16v16H4z"/><path d="M4 10h16M10 4v16"/></svg>';

const ICON_EXTERNAL =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"/><circle cx="12" cy="12" r="3"/></svg>';

interface ExplorerContextTarget {
  path: string;
  name: string;
  kind: string;
  action: string;
  text: boolean;
  inArchive: boolean;
  archivePath: string;
}

let pendingExplorerContext: ExplorerContextTarget | null = null;

function hideExplorerContextMenu() {
  pendingExplorerContext = null;
  els.explorerContextMenu?.classList.add('hidden');
}

function showExplorerContextMenu(row: HTMLElement, x: number, y: number) {
  const menu = els.explorerContextMenu;
  if (!menu || !row.dataset.path || row.dataset.kind === 'dir') return;
  pendingExplorerContext = {
    path: row.dataset.path,
    name: row.querySelector('.explorer-row-name')?.textContent
      || row.dataset.path.split('/').pop()
      || row.dataset.path,
    kind: row.dataset.kind || 'file',
    action: row.dataset.action || '',
    text: row.dataset.text === '1',
    inArchive: state.explorerSection?.kind === 'apk',
    archivePath: state.explorerSection?.path || '',
  };
  menu.classList.remove('hidden');
  const rect = menu.getBoundingClientRect();
  const margin = 8;
  const left = Math.max(margin, Math.min(x, window.innerWidth - rect.width - margin));
  const top = Math.max(margin, Math.min(y, window.innerHeight - rect.height - margin));
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
  els.explorerContextHex?.focus();
}

function editorDirty(): boolean {
  return state.editor.readable
    && (els.editorArea as HTMLTextAreaElement).value !== state.editor.saved;
}

/// Несохранённые правки спрашиваем перед уходом из файла: иначе
/// половина работы пропала бы по клику в соседний файл.
async function confirmEditorDiscard(): Promise<boolean> {
  if (
    editorDirty()
    && !(await uiConfirm(`"${state.editor.name}" has unsaved changes.\n\nDiscard them?`, {
      title: 'Unsaved changes',
      confirmLabel: 'Discard',
      danger: true,
    }))
  ) {
    return false;
  }
  if (!(await confirmHexDiscard())) return false;
  return confirmDexDiscard();
}

const EDITOR_CLOSE_CLEANUP_MS = 240;
let editorCloseTimer = 0;

function cancelEditorCloseCleanup() {
  if (editorCloseTimer) {
    window.clearTimeout(editorCloseTimer);
    editorCloseTimer = 0;
  }
}

function resetEditor() {
  cancelEditorCloseCleanup();
  state.editor = { path: '', name: '', saved: '', readable: false, note: '', noteError: false, xml: null };
  (els.editorArea as HTMLTextAreaElement).value = '';
  clearEditorLayers();
  els.editorOverlay!.classList.remove('active');
}

/// Слои под редактором живут между открытиями файлов, поэтому при
/// закрытии их надо очистить: иначе в проводнике остался бы текст
/// прошлого файла.
function clearEditorLayers() {
  els.editorCode!.textContent = '';
  els.editorGutterNumbers!.innerHTML = '';
  els.editorActiveLine!.style.height = '0px';
  els.editorGutterActive!.style.height = '0px';
  gutterLineCount = 0;

  state.find = { open: false, query: '', matches: [], current: -1 };
  els.editorFind!.classList.add('hidden');
  (els.findInput as HTMLInputElement).value = '';
}


/// Смена проекта обнуляет проводник: разделы и открытый файл
/// принадлежат прежнему проекту.
function resetExplorer() {
  state.explorerSection = null;
  state.explorerPath = '';
  state.explorerEntries = [];
  state.explorerFilter = '';
  state.explorerApks = [];
  state.explorerArsc = [];
  state.explorerExtraSources = [];
  state.resources = emptyResourceState();
  resetDexEditor();
  hideExplorerContextMenu();
  (els.explorerSearch as HTMLInputElement).value = '';
  resetEditor();
  resetHexEditor();
  renderExplorer();
}

/// Apk в папке проекта: нужны и разделы, и smali-папки разобранных dex.
async function loadApks() {
  if (!state.currentProject) {
    state.explorerApks = [];
    return;
  }

  try {
    state.explorerApks = await invoke('list_project_apks', {
      projectName: state.currentProject.name,
    }) || [];
  } catch (err) {
    console.error('Failed to load apks:', err);
    state.explorerApks = [];
  }
}

/// Самостоятельные `.arsc` в корне проекта: открываются редактором
/// таблицы ресурсов, как и `resources.arsc` внутри apk.
async function loadArsc() {
  if (!state.currentProject) {
    state.explorerArsc = [];
    return;
  }

  try {
    state.explorerArsc = await invoke('list_project_arsc', {
      projectName: state.currentProject.name,
    }) || [];
  } catch (err) {
    console.error('Failed to load arsc tables:', err);
    state.explorerArsc = [];
  }
}

/// Источники для шапки проводника: разделы проекта, apk и smali-папки
/// тех dex, которые уже разобраны. В списке они неразличимы, если не
/// подписать, — поэтому у apk и smali свои подписи.
function explorerSources(): ExplorerSource[] {
  const sources: ExplorerSource[] = state.sections.map((section: any) => ({
    kind: 'section',
    name: section.name,
    path: section.path,
  }));

  for (const apk of state.explorerApks) {
    sources.push({ kind: 'apk', name: apk.name, path: apk.path });

    for (const dex of apk.dexes || []) {
      if (!dex.smaliDir) continue;
      sources.push({
        kind: 'smali',
        name: `${dex.name} (smali)`,
        path: dex.smaliDir,
        apkPath: apk.path,
        dex: dex.name,
      });
    }
  }

  for (const table of state.explorerArsc) {
    sources.push({ kind: 'arsc', name: `${table.name} (arsc)`, path: table.path, size: table.size });
  }

  sources.push(...state.explorerExtraSources);
  return sources;
}

/// Открывает apk, лежащий внутри раздела (`vendor/overlay/app.apk`).
/// Такой apk не перечислялся среди файлов проекта, поэтому источник
/// добавляется на лету и остаётся в списке до смены проекта.
function openApkSource(path: string, name: string) {
  const source: ExplorerSource = { kind: 'apk', name, path };
  addExtraSource(source);
  void selectExplorerSource(sourceKey(source));
}

/// Переключает проводник на источник по его ключу. Используется и
/// списком в шапке, и кликом по apk внутри раздела: такой apk сначала
/// добавляется в источники, а потом открывается как архив.
async function selectExplorerSource(key: string) {
  const source = explorerSources().find((candidate) => sourceKey(candidate) === key);
  if (!source) return;

  if (!(await confirmEditorDiscard())) {
    // Отменённый выбор возвращает список к прежнему источнику.
    renderExplorer();
    return;
  }

  state.explorerSection = source;
  state.explorerEntries = [];
  state.explorerPath = '';
  resetEditor();
  renderExplorer();
}

/// Добавляет источник, которого нет в списке разделов проекта: apk из
/// overlay или разобранный smali. Ключ у них — путь, поэтому повторное
/// открытие не плодит дубликаты.
function addExtraSource(source: ExplorerSource) {
  state.explorerExtraSources = [
    ...state.explorerExtraSources.filter((candidate) => candidate.path !== source.path),
    source,
  ];
}

/// Проводник читает диск, поэтому перечитываем список разделов при
/// каждом входе во вкладку: папка могла появиться или исчезнуть.
async function refreshExplorerSources() {
  await loadSections();
  await loadApks();
  await loadArsc();
  renderExplorer();
}

/// Список разделов в шапке проводника. Без открытого проекта или без
/// распакованных разделов показываем, что делать, а не пустоту.
function renderExplorer() {
  const hasProject = !!state.currentProject;
  const sources = hasProject ? explorerSources() : [];
  const select = els.explorerSection as HTMLSelectElement;

  if (!hasProject) {
    state.explorerSection = null;
    state.explorerEntries = [];
    select.innerHTML = '<option value="">No project open</option>';
    select.disabled = true;
  } else if (sources.length === 0) {
    state.explorerSection = null;
    state.explorerEntries = [];
    select.innerHTML = '<option value="">No unpacked sections</option>';
    select.disabled = true;
  } else {
    select.disabled = false;
    select.innerHTML = sources
      .map((source) => `<option value="${escapeHtml(sourceKey(source))}">${escapeHtml(source.name)}</option>`)
      .join('');

    // Источник мог исчезнуть (папку удалили), а мог и появиться — тогда
    // берём первый.
    const wanted = state.explorerSection;
    const found = sources.find((source) => sourceKey(source) === (wanted ? sourceKey(wanted) : '')) || sources[0];
    state.explorerSection = found;
    select.value = sourceKey(found);
  }

  const ready = !!state.explorerSection;
  (els.explorerSearch as HTMLInputElement).disabled = !ready;
  els.explorerRefresh!.classList.toggle('hidden', !ready);

  // APKEditor собирает и smali, и JSON-таблицу ресурсов из одной рабочей
  // папки, поэтому build доступен и при просмотре apk. Редактор dex
  // открывается и для apk, и для уже разобранной папки smali.
  const canBuildApk = state.explorerSection?.kind === 'smali' || state.explorerSection?.kind === 'apk';
  els.explorerBuild!.classList.toggle('hidden', !canBuildApk);
  const canEditDex = state.explorerSection?.kind === 'apk'
    || (state.explorerSection?.kind === 'smali' && !!state.explorerSection.apkPath);
  els.explorerDex!.classList.toggle('hidden', !canEditDex);
  (els.explorerUp as HTMLButtonElement).disabled = !ready || !state.explorerPath;

  if (!ready) {
    state.explorerPath = '';
    els.explorerCrumbs!.innerHTML = '';
    els.explorerList!.innerHTML = `
      <div class="explorer-empty">${
        hasProject
          ? 'Nothing to browse yet — unpack an image or import an .apk or .arsc'
          : 'Open a project to browse its unpacked sections'
      }</div>`;
    renderEditor();
    return;
  }

  renderExplorerCrumbs();
  // Список разделов мог измениться, поэтому при входе во вкладку
  // перечитываем папку, а не показываем прошлый список. Пока вкладка не
  // видна, диск не трогаем вовсе.
  if (state.currentView === 'explorer') {
    void openExplorerDir(state.explorerPath, true);
  }
  renderEditor();
}

/// Ключ источника в `<select>`: имя одинаковое у apk и его smali, а
/// выбрать надо именно один из них.
function sourceKey(source: ExplorerSource): string {
  return `${source.kind}:${source.path}`;
}

/// Хлебные крошки: раздел и каждый уровень вложенности. Клик по
/// уровню возвращает в его папку.
function renderExplorerCrumbs() {
  const section = state.explorerSection;
  if (!section) {
    els.explorerCrumbs!.innerHTML = '';
    return;
  }

  const parts = state.explorerPath.split('/').filter(Boolean);
  const crumbs = [`<button class="crumb" data-path="">${escapeHtml(section.name)}</button>`];

  parts.forEach((part, i) => {
    const isLast = i === parts.length - 1;
    crumbs.push(`<span class="crumb-sep">/</span>`);
    crumbs.push(
      isLast
        ? `<span class="crumb crumb-current">${escapeHtml(part)}</span>`
        : `<button class="crumb" data-path="${escapeHtml(parts.slice(0, i + 1).join('/'))}">${escapeHtml(part)}</button>`,
    );
  });

  els.explorerCrumbs!.innerHTML = crumbs.join('');

  els.explorerCrumbs!.querySelectorAll('.crumb[data-path]').forEach((btn) => {
    btn.addEventListener('click', () => {
      openExplorerDir((btn as HTMLElement).dataset.path || '');
    });
  });
}

async function openExplorerDir(path: string, keepFilter = false) {
  const source = state.explorerSection;
  if (!source) return;
  if (!(await confirmEditorDiscard())) return;
  hideExplorerContextMenu();

  const previousPath = state.explorerPath;
  state.explorerPath = path;
  if (!keepFilter) {
    state.explorerFilter = '';
    (els.explorerSearch as HTMLInputElement).value = '';
  }
  renderExplorerCrumbs();
  els.explorerList!.innerHTML = `<div class="explorer-row explorer-row-loading" role="status"><span class="explorer-row-icon explorer-row-spinner"></span><span class="explorer-row-name">Reading ${escapeHtml(path || source.name)}…</span></div>`;

  try {
    // В apk файлы лежат в архиве: список берётся из zip, а не с диска.
    // Самостоятельный .arsc — один файл, его строка сразу открывает
    // редактор таблицы ресурсов.
    const projectName = state.currentProject?.name;
    if (source.kind === 'arsc') {
      state.explorerEntries = [{
        path: source.path,
        name: source.name.replace(/ \(arsc\)$/, ''),
        kind: 'file',
        action: 'open-arsc',
        text: false,
        size: source.size || 0,
      }];
    } else if (source.kind === 'apk') {
      state.explorerEntries = await invoke<any[]>('apk_list', { projectName, path: source.path, prefix: path }) || [];
    } else {
      state.explorerEntries = await invoke<any[]>('list_section_dir', { sectionPath: source.path, subPath: path }) || [];
    }
  } catch (err) {
    state.explorerEntries = [];
    els.explorerList!.innerHTML = `
      <div class="explorer-state explorer-state-error" role="alert">
        <strong>Couldn’t read this location</strong>
        <span>${escapeHtml(errorText(err))}</span>
        <button class="btn btn-ghost" type="button" data-explorer-retry>Try again</button>
      </div>`;
    els.explorerList!.querySelector('[data-explorer-retry]')?.addEventListener('click', () => {
      void openExplorerDir(path, true);
    });
    return;
  }

  renderExplorerList();
  animateListEnter(els.explorerList!, listEnterDirection(previousPath, path));
  (els.explorerUp as HTMLButtonElement).disabled = !state.explorerPath;
}

function openExplorerParent() {
  const parent = state.explorerPath.split('/').filter(Boolean).slice(0, -1).join('/');
  void openExplorerDir(parent);
}

function renderExplorerList() {
  hideExplorerContextMenu();
  const needle = (state.explorerFilter || '').trim().toLowerCase();
  const inArchive = state.explorerSection?.kind === 'apk';
  const entries = state.explorerEntries.filter((e: any) =>
    !needle || String(e.name).toLowerCase().includes(needle));

  if (state.explorerEntries.length === 0) {
    els.explorerList!.innerHTML = `
      <div class="explorer-state" role="status">
        <span class="explorer-state-mark" aria-hidden="true">—</span>
        <strong>This folder is empty</strong>
        <span>No files or folders at this location.</span>
      </div>`;
    return;
  }

  if (entries.length === 0) {
    els.explorerList!.innerHTML = `
      <div class="explorer-state" role="status">
        <span class="explorer-state-mark" aria-hidden="true">⌕</span>
        <strong>No matches</strong>
        <span>Nothing in this folder matches “${escapeHtml(needle)}”.</span>
      </div>`;
    return;
  }

  els.explorerList!.innerHTML = entries.map((e: any) => {
    const isDir = e.kind === 'dir';
    const isArsc = !inArchive && !isDir && e.kind !== 'link' && /\.arsc$/i.test(String(e.name));
    const action = e.action || (isArsc ? 'open-arsc' : '');
    const icon = isDir
      ? ICON_FOLDER
      : e.kind === 'link'
        ? ICON_LINK
        : inArchive
          // В архиве dex и таблица ресурсов помечены отдельно: они
          // открывают не себя, а разбор этого apk.
          ? action === 'open-dex'
            ? ICON_DEX
            : action === 'open-arsc'
              ? ICON_ARSC
              : action === 'open-xml'
                ? ICON_XML
                : ICON_FILE
          : action === 'open-arsc'
            ? ICON_ARSC
            : e.text ? ICON_TEXT : ICON_FILE;

    const selected = state.editor.path === e.path ? ' selected' : '';
    const size = isDir || e.kind === 'link' || !e.size ? '' : `<span class="explorer-row-size">${formatSize(e.size)}</span>`;
    const type = isDir ? 'Folder' : e.kind === 'link' ? 'Link' : e.text ? 'Text' : 'File';
    const badge = inArchive && e.smali ? '<span class="dex-badge">smali</span>' : '';

    return `
    <div class="explorer-row${selected}" data-path="${escapeHtml(e.path)}" data-kind="${escapeHtml(e.kind)}"
         data-action="${escapeHtml(action)}" data-text="${e.text ? '1' : '0'}" role="listitem" tabindex="0"
         aria-label="${escapeHtml(`${e.name}, ${type}${e.size ? `, ${formatSize(e.size)}` : ''}`)}">
      <span class="explorer-row-icon">${icon}</span>
      <span class="explorer-row-name" title="${escapeHtml(e.name)}">${escapeHtml(e.name)}</span>
      ${badge}
      <span class="explorer-row-type">${type}</span>
      ${size}
      ${inArchive && action !== 'external'
        ? ''
        : `<button class="explorer-row-open" type="button" title="Open with the system app" aria-label="Open ${escapeHtml(e.name)} with the system app">${ICON_EXTERNAL}</button>`}
    </div>`;
  }).join('');

  els.explorerList!.querySelectorAll('.explorer-row').forEach((row) => {
    const el = row as HTMLElement;

    el.addEventListener('click', (e) => {
      if ((e.target as HTMLElement).closest('.explorer-row-open')) return;

      const path = el.dataset.path!;
      const action = el.dataset.action || '';

      if (inArchive) {
        // Внутри apk путь записи уже задан от корня архива, а на диске
        // такой папки нет: ничего вырезать из префикса не нужно.
        if (el.dataset.kind === 'dir') {
          void openExplorerDir(path);
        } else if (action === 'open-dex') {
          void requestOpenDexEditor(state.explorerSection!.path, path.split('/').pop() || path);
        } else if (action === 'open-arsc') {
          void openApkResources();
        } else if (action === 'open-xml') {
          void openApkXmlFile(state.explorerSection!.path, path);
        } else {
          // Остальные файлы архива править нечем — открываем сам apk.
          invoke('open_image', { path: state.explorerSection!.path }).catch((err) => alertError(err));
        }
        return;
      }

      if (el.dataset.kind === 'dir') {
        void openExplorerDir(joinExplorerPath(path));
        return;
      }

      if (action === 'open-arsc') {
        void openStandaloneArsc(path);
        return;
      }

      const name = path.split('/').pop() || path;

      // В разделах лежат apk из overlay — их тоже открываем как apk,
      // а не как текст: расширение `.apk` ничего не значит без проверки
      // содержимого, иначе архив уехал бы в редактор.
      if (/\.apk$/i.test(name)) {
        openApkSource(path, name);
        return;
      }

      void openEditorFile(path, el.dataset.text === '1');
    });

    el.addEventListener('keydown', (event) => {
      if (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10')) {
        event.preventDefault();
        const rect = el.getBoundingClientRect();
        showExplorerContextMenu(el, rect.left + 24, rect.bottom);
        return;
      }
      if (event.key !== 'Enter' && event.key !== ' ') return;
      event.preventDefault();
      el.click();
    });

    el.addEventListener('contextmenu', (event) => {
      if (el.dataset.kind === 'dir' || !el.dataset.path) return;
      event.preventDefault();
      showExplorerContextMenu(el, event.clientX, event.clientY);
    });

    el.querySelector('.explorer-row-open')?.addEventListener('click', (e) => {
      e.stopPropagation();
      // Путь записи внутри архива на диске не существует, поэтому наружу
      // отдаём сам apk, а не строку вида `res/values/strings.xml`.
      const path = inArchive ? state.explorerSection!.path : el.dataset.path!;
      invoke('open_image', { path }).catch((err) => alertError(err));
    });
  });
}

/// Путь папки относительно раздела: бэкенд отдаёт абсолютные пути,
/// а крошки и навигация живут внутри раздела.
function joinExplorerPath(absolutePath: string): string {
  const root = state.explorerSection?.path;
  if (!root) return '';
  const prefix = root.endsWith('/') ? root : `${root}/`;
  return absolutePath.startsWith(prefix) ? absolutePath.slice(prefix.length) : '';
}

/// Подсветка открытого файла. Список перерисовывать не нужно: файл
/// открывается уже после того, как папка показана, и полная
/// перерисовка сбрасывала бы позицию прокрутки длинного списка.
function syncExplorerSelection() {
  els.explorerList!.querySelectorAll('.explorer-row').forEach((row) => {
    row.classList.toggle('selected', (row as HTMLElement).dataset.path === state.editor.path);
  });
}

/// Открывает XML-запись apk: бэкенд разбирает apk в XML-режиме и
/// возвращает текстовый файл, который дальше правит обычный редактор.
async function openApkXmlFile(apkPath: string, entry: string) {
  if (!state.currentProject) return;

  let xml: any;
  beginApkProgress();
  try {
    xml = await invoke<any>('apk_xml_open', {
      projectName: state.currentProject.name,
      path: apkPath,
      entry,
    });
  } catch (err) {
    console.error('Failed to open XML entry:', err);
    alertError(err);
    return;
  } finally {
    endApkProgress();
  }
  if (!xml?.path) return;
  await openEditorFile(xml.path, true, { apkPath, entry: xml.entry || entry });
}

async function openEditorFile(
  path: string,
  isText: boolean,
  xml: { apkPath: string; entry: string } | null = null,
) {
  if (!(await confirmEditorDiscard())) return;

  // Заголовок показываем сразу, а содержимое — когда придёт: файл
  // на пару мегабайт читается не мгновенно.
  state.editor.path = path;
  state.editor.name = path.split(/[\\/]/).pop() || path;
  state.editor.readable = false;
  state.editor.saved = '';
  state.editor.note = isText ? 'Reading…' : 'This file is not text — open it with the system app';
  state.editor.noteError = false;
  state.editor.xml = xml;
  (els.editorArea as HTMLTextAreaElement).value = '';
  renderCodeLayer();
  renderEditor();
  showEditorOverlay();

  if (!isText) return;

  try {
    const file = await invoke<any>('read_text_file', { path });
    // Пока файл читался, пользователь мог уйти в другой: тогда ответ
    // уже не про то, что открыто.
    if (state.editor.path !== path) return;

    state.editor.name = file.name || state.editor.name;
    state.editor.saved = file.content ?? '';
    state.editor.readable = true;
    state.editor.note = xml ? 'Decoded from the apk — Build apk applies edits' : '';
    (els.editorArea as HTMLTextAreaElement).value = state.editor.saved;
    renderCodeLayer();
    (els.editorArea as HTMLTextAreaElement).focus();
  } catch (err) {
    if (state.editor.path !== path) return;
    state.editor.readable = false;
    state.editor.note = errorText(err);
    state.editor.noteError = true;
  }

  renderEditor();
}

/// Показывает редактор на всё окно. Класс снимается и ставится снова
/// через принудительный reflow: иначе браузер увидит, что класс не
/// менялся, и второй раз не проиграет анимацию.
function showEditorOverlay() {
  cancelEditorCloseCleanup();
  const overlay = els.editorOverlay!;
  overlay.classList.remove('active');
  void overlay.offsetHeight;
  overlay.classList.add('active');
}

async function closeEditor() {
  if (!state.editor.path) return;
  if (!(await confirmEditorDiscard())) return;

  state.editor.path = '';
  state.editor.name = '';
  state.editor.readable = false;
  state.editor.saved = '';
  state.editor.note = '';
  state.editor.noteError = false;
  state.editor.xml = null;
  cancelEditorCloseCleanup();
  els.editorOverlay!.classList.remove('active');
  // Текст и подсветка остаются в DOM, пока окно гаснет: иначе анимация
  // закрытия показывала бы уже пустой редактор.
  editorCloseTimer = window.setTimeout(() => {
    editorCloseTimer = 0;
    if (state.editor.path) return;
    (els.editorArea as HTMLTextAreaElement).value = '';
    clearEditorLayers();
  }, EDITOR_CLOSE_CLEANUP_MS);
  syncExplorerSelection();
}

function renderEditor() {
  syncExplorerSelection();

  els.editorName!.textContent = state.editor.name;
  els.editorPath!.textContent = state.editor.path;
  els.editorNote!.textContent = state.editor.note;
  els.editorNote!.classList.toggle('error', state.editor.noteError);

  const dirty = editorDirty();
  (els.editorSave as HTMLButtonElement).disabled = !state.editor.readable || !dirty;
  (els.editorRevert as HTMLButtonElement).disabled = !state.editor.readable || !dirty;
  if (els.editorReset) {
    els.editorReset.classList.toggle('hidden', !state.editor.xml);
    (els.editorReset as HTMLButtonElement).disabled = !state.editor.readable;
  }

  els.editorState!.textContent = state.editor.readable ? (dirty ? 'Modified' : 'Saved') : 'Read only';
  els.editorState!.className = `editor-state${dirty ? ' dirty' : ''}`;
}

// ─── HEX-редактор ─────────────────────────────────────────────────────
// Файл открывается целиком (до лимита на бэкенде) в Uint8Array, а на
// экран попадают только видимые строки: 16 байт в строке, смещение, hex
// и ASCII. Правка идёт поверх буфера, сохранение отправляет его обратно
// одной base64-строкой.

const HEX_BYTES_PER_ROW = 16;
const HEX_ROW_HEIGHT = 24;
const HEX_HEADER_HEIGHT = 28;
const HEX_OVERSCAN = 8;
const HEX_DIGITS = '0123456789ABCDEF';

let hexOpenSeq = 0;
let hexRenderFrame = 0;
let hexCloseTimer = 0;
let hexDragging = false;

function hexDirty(): boolean {
  return state.hex.open && state.hex.modified.size > 0;
}

async function confirmHexDiscard(): Promise<boolean> {
  if (!hexDirty()) return true;
  return uiConfirm(`"${state.hex.name}" has unsaved hex changes.\n\nDiscard them?`, {
    title: 'Unsaved changes',
    confirmLabel: 'Discard',
    danger: true,
  });
}

function cancelHexCloseCleanup() {
  if (hexCloseTimer) {
    window.clearTimeout(hexCloseTimer);
    hexCloseTimer = 0;
  }
}

function clearHexDom() {
  els.hexRows!.innerHTML = '';
  els.hexSpacer!.style.height = '0px';
  els.hexNote!.textContent = '';
  els.hexNote!.classList.remove('error');
  els.hexSearchCount!.textContent = '';
  els.hexSearchCount!.classList.remove('none');
  els.hexCaret!.textContent = '0 bytes';
  (els.hexGoto as HTMLInputElement).value = '';
  (els.hexSearchInput as HTMLInputElement).value = '';
}

function resetHexEditor() {
  hexOpenSeq++;
  cancelHexCloseCleanup();
  state.hex = emptyHexState();
  els.hexOverlay?.classList.remove('active');
  hexCloseTimer = window.setTimeout(() => {
    hexCloseTimer = 0;
    if (state.hex.open) return;
    clearHexDom();
  }, 240);
}

function base64ToBytes(encoded: string): Uint8Array {
  const binary = atob(encoded);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = '';
  const chunk = 0x4000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

function hexAsciiChar(byte: number): string {
  if (byte < 0x20 || byte > 0x7e) return '.';
  if (byte === 0x26) return '&amp;';
  if (byte === 0x3c) return '&lt;';
  if (byte === 0x3e) return '&gt;';
  return String.fromCharCode(byte);
}

function hexSelectionRange(hex: HexState): [number, number] | null {
  if (hex.bytes.length === 0 || hex.anchor === hex.cursor) return null;
  return hex.anchor < hex.cursor ? [hex.anchor, hex.cursor] : [hex.cursor, hex.anchor];
}

function renderHexRow(row: number, selection: [number, number] | null): string {
  const hex = state.hex;
  const start = row * HEX_BYTES_PER_ROW;
  const offset = start.toString(16).toUpperCase().padStart(8, '0');
  let groups = '';

  for (let g = 0; g < 2; g++) {
    let group = '';
    for (let j = 0; j < 8; j++) {
      const index = start + g * 8 + j;
      if (index >= hex.bytes.length) {
        group += '<span class="hex-byte hex-pad"></span>';
        continue;
      }
      const byte = hex.bytes[index];
      const classes = ['hex-byte'];
      if (selection && index >= selection[0] && index <= selection[1]) classes.push('selected');
      if (index === hex.cursor) classes.push('cursor');
      if (hex.modified.has(index)) classes.push('modified');
      const hi = index === hex.cursor && hex.mode === 'hex' && hex.nibble === 0 ? ' active' : '';
      const lo = index === hex.cursor && hex.mode === 'hex' && hex.nibble === 1 ? ' active' : '';
      group += `<span class="${classes.join(' ')}" data-index="${index}">`
        + `<span class="hex-nibble${hi}" data-nibble="0">${HEX_DIGITS[byte >> 4]}</span>`
        + `<span class="hex-nibble${lo}" data-nibble="1">${HEX_DIGITS[byte & 0x0f]}</span>`
        + '</span>';
    }
    groups += `<span class="hex-group">${group}</span>`;
  }

  let ascii = '';
  for (let j = 0; j < HEX_BYTES_PER_ROW; j++) {
    const index = start + j;
    if (index >= hex.bytes.length) {
      ascii += '<span class="hex-char hex-pad"></span>';
      continue;
    }
    const classes = ['hex-char'];
    if (selection && index >= selection[0] && index <= selection[1]) classes.push('selected');
    if (index === hex.cursor) classes.push('cursor');
    if (hex.modified.has(index)) classes.push('modified');
    ascii += `<span class="${classes.join(' ')}" data-index="${index}">${hexAsciiChar(hex.bytes[index])}</span>`;
  }

  return `<div class="hex-row" style="top:${row * HEX_ROW_HEIGHT}px">`
    + '<span class="hex-main">'
    + `<span class="hex-offset">${offset}</span>`
    + `<span class="hex-bytes">${groups}</span>`
    + '</span>'
    + `<span class="hex-ascii">${ascii}</span>`
    + '</div>';
}

function renderHexWindow() {
  if (!els.hexRows || !els.hexViewport || !els.hexSpacer) return;
  const hex = state.hex;
  const total = hex.bytes.length;
  const rows = Math.ceil(total / HEX_BYTES_PER_ROW);
  els.hexSpacer.style.height = `${rows * HEX_ROW_HEIGHT}px`;
  if (rows === 0) {
    els.hexRows.innerHTML = '';
    return;
  }

  const viewport = els.hexViewport;
  const headerHeight = els.hexColumns?.offsetHeight || HEX_HEADER_HEIGHT;
  const viewHeight = viewport.clientHeight || 400;
  const scrollTop = viewport.scrollTop;
  const first = Math.max(0, Math.floor(scrollTop / HEX_ROW_HEIGHT) - HEX_OVERSCAN);
  const last = Math.min(
    rows,
    Math.max(first + 1, Math.ceil((scrollTop + viewHeight - headerHeight) / HEX_ROW_HEIGHT) + HEX_OVERSCAN + 1),
  );
  const selection = hexSelectionRange(hex);
  let html = '';
  for (let row = first; row < last; row++) html += renderHexRow(row, selection);
  els.hexRows.innerHTML = html;
}

function scheduleHexRender() {
  if (hexRenderFrame) return;
  hexRenderFrame = requestAnimationFrame(() => {
    hexRenderFrame = 0;
    renderHexWindow();
  });
}

function renderHexSearchCount() {
  const search = state.hex.search;
  if (search.matches.length > 0 && search.current >= 0) {
    els.hexSearchCount!.textContent = `${search.current + 1} / ${search.matches.length}`;
    els.hexSearchCount!.classList.remove('none');
  } else if (search.searched) {
    els.hexSearchCount!.textContent = 'No matches';
    els.hexSearchCount!.classList.add('none');
  } else {
    els.hexSearchCount!.textContent = '';
    els.hexSearchCount!.classList.remove('none');
  }
}

function renderHexEditor() {
  const hex = state.hex;
  const hasBytes = hex.bytes.length > 0;
  const dirty = hexDirty();

  els.hexName!.textContent = hex.name;
  els.hexPath!.textContent = hex.path;
  els.hexPath!.title = hex.path;

  if (!hasBytes) {
    els.hexCaret!.textContent = hex.loading ? 'Reading…' : '0 bytes';
  } else {
    const start = Math.min(hex.anchor, hex.cursor);
    const end = Math.max(hex.anchor, hex.cursor);
    const selected = end - start + 1;
    const offset = `0x${hex.cursor.toString(16).toUpperCase().padStart(8, '0')}`;
    const detail = selected > 1
      ? `${selected} bytes selected`
      : hex.mode === 'hex'
        ? (hex.nibble === 0 ? 'hex hi' : 'hex lo')
        : 'ASCII';
    els.hexCaret!.textContent = `${offset} · ${detail}`;
  }

  const stateText = hex.loading
    ? 'Loading…'
    : hex.saving
      ? 'Saving…'
      : hex.noteError && !hasBytes
        ? 'Read only'
        : dirty
          ? 'Modified'
          : 'Saved';
  els.hexState!.textContent = stateText;
  els.hexState!.className = `editor-state${dirty ? ' dirty' : ''}${hex.noteError && !hasBytes ? ' error' : ''}`;

  els.hexNote!.textContent = hex.note;
  els.hexNote!.classList.toggle('error', hex.noteError);

  const busy = hex.loading || hex.saving;
  (els.hexSave as HTMLButtonElement).disabled = busy || !hasBytes || !dirty;
  (els.hexRevert as HTMLButtonElement).disabled = busy || !hasBytes || !dirty;
  const canOpenExternally = !!hex.target && hex.target.kind === 'disk';
  (els.hexOpen as HTMLButtonElement).disabled = busy || !canOpenExternally;
  els.hexOpen!.classList.toggle('hidden', !canOpenExternally);

  const empty = els.hexEmpty!;
  empty.classList.toggle('hidden', hex.loading || hasBytes);
  if (!hasBytes) {
    empty.textContent = hex.loading
      ? 'Reading file…'
      : hex.noteError
        ? 'Could not open file'
        : 'Empty file — there are no bytes to edit';
  }

  renderHexSearchCount();
  renderHexWindow();
}

function ensureHexCursorVisible() {
  const hex = state.hex;
  const viewport = els.hexViewport!;
  if (!hex.bytes.length) return;
  const row = Math.floor(hex.cursor / HEX_BYTES_PER_ROW);
  const rowTop = row * HEX_ROW_HEIGHT;
  const headerHeight = els.hexColumns?.offsetHeight || HEX_HEADER_HEIGHT;
  const visibleHeight = Math.max(HEX_ROW_HEIGHT, viewport.clientHeight - headerHeight);
  if (rowTop < viewport.scrollTop) {
    viewport.scrollTop = rowTop;
  } else if (rowTop + HEX_ROW_HEIGHT > viewport.scrollTop + visibleHeight) {
    viewport.scrollTop = rowTop + HEX_ROW_HEIGHT - visibleHeight;
  }
  scheduleHexRender();
}

function showHexOverlay() {
  cancelHexCloseCleanup();
  const overlay = els.hexOverlay!;
  overlay.classList.remove('active');
  void overlay.offsetHeight;
  overlay.classList.add('active');
}

async function openHexFile(target: HexTarget, name: string, displayPath: string) {
  if (!(await confirmEditorDiscard())) return;
  hideExplorerContextMenu();
  const seq = ++hexOpenSeq;
  cancelHexCloseCleanup();
  state.hex = {
    ...emptyHexState(),
    open: true,
    target,
    name,
    path: displayPath,
    loading: true,
    note: 'Reading…',
  };
  (els.hexGoto as HTMLInputElement).value = '';
  (els.hexSearchInput as HTMLInputElement).value = '';
  (els.hexSearchInput as HTMLInputElement).placeholder = 'DE AD BE EF';
  (els.hexSearchMode as HTMLSelectElement).value = 'hex';
  els.hexViewport!.scrollTop = 0;
  els.hexRows!.innerHTML = '';
  els.hexSpacer!.style.height = '0px';
  renderHexEditor();
  showHexOverlay();

  try {
    const file = target.kind === 'apk'
      ? await invoke<any>('apk_read_hex', { path: target.path, entry: target.entry })
      : await invoke<any>('read_hex_file', { path: target.path });
    if (hexOpenSeq !== seq || !state.hex.open) return;
    if (!file || typeof file.data !== 'string') {
      throw new Error('Could not read file bytes');
    }
    const bytes = base64ToBytes(file.data);
    state.hex.bytes = bytes;
    state.hex.original = bytes.slice();
    state.hex.loading = false;
    state.hex.note = target.kind === 'apk'
      ? 'Archive entry — Save writes it back into the apk'
      : '';
    state.hex.noteError = false;
    state.hex.name = file.name || name;
    renderHexEditor();
    ensureHexCursorVisible();
    els.hexViewport!.focus();
  } catch (err) {
    if (hexOpenSeq !== seq || !state.hex.open) return;
    state.hex.loading = false;
    state.hex.note = errorText(err);
    state.hex.noteError = true;
    renderHexEditor();
  }
}

async function closeHexEditor() {
  if (!state.hex.open) return;
  if (state.hex.saving) return;
  if (!(await confirmHexDiscard())) return;
  resetHexEditor();
}

function hexWriteByte(index: number, value: number) {
  const hex = state.hex;
  if (hex.loading || hex.saving || index < 0 || index >= hex.bytes.length) return;
  const before = hex.bytes[index];
  if (before === value) return;
  hex.bytes[index] = value;
  if (value !== hex.original[index]) hex.modified.add(index);
  else hex.modified.delete(index);

  const time = Date.now();
  const last = hex.undo[hex.undo.length - 1];
  if (last && last.index === index && last.after === before && time - last.time < 1000) {
    last.after = value;
    last.time = time;
  } else {
    hex.undo.push({ index, before, after: value, time });
  }
  hex.redo.length = 0;
  hex.search.matches = [];
  hex.search.current = -1;
  hex.search.searched = false;
  hex.note = '';
  hex.noteError = false;
}

function hexApplyHistory(index: number, value: number) {
  const hex = state.hex;
  hex.bytes[index] = value;
  if (value !== hex.original[index]) hex.modified.add(index);
  else hex.modified.delete(index);
  hex.search.matches = [];
  hex.search.current = -1;
  hex.search.searched = false;
  hex.note = '';
  hex.noteError = false;
}

function hexUndo() {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.undo.length === 0) return;
  const edit = hex.undo.pop()!;
  hexApplyHistory(edit.index, edit.before);
  hex.redo.push(edit);
  hex.cursor = edit.index;
  hex.anchor = edit.index;
  hex.nibble = 0;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexRedo() {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.redo.length === 0) return;
  const edit = hex.redo.pop()!;
  hexApplyHistory(edit.index, edit.after);
  hex.undo.push(edit);
  hex.cursor = edit.index;
  hex.anchor = edit.index;
  hex.nibble = 0;
  renderHexEditor();
  ensureHexCursorVisible();
}

function revertHex() {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.modified.size === 0) return;
  hex.bytes.set(hex.original);
  hex.modified.clear();
  hex.undo = [];
  hex.redo = [];
  hex.search.matches = [];
  hex.search.current = -1;
  hex.search.searched = false;
  hex.nibble = 0;
  hex.note = 'Reverted to saved bytes';
  hex.noteError = false;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexSelectAt(index: number, mode: 'hex' | 'ascii', nibble: 0 | 1, extend: boolean) {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.bytes.length === 0) return;
  const clamped = Math.max(0, Math.min(hex.bytes.length - 1, index));
  hex.cursor = clamped;
  if (!extend) hex.anchor = clamped;
  hex.mode = mode;
  hex.nibble = mode === 'hex' ? nibble : 0;
  renderHexEditor();
}

function hexMoveCursor(index: number, extend: boolean) {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.bytes.length === 0) return;
  const next = Math.max(0, Math.min(hex.bytes.length - 1, index));
  const changed = next !== hex.cursor || (!extend && hex.anchor !== next);
  hex.cursor = next;
  if (!extend) hex.anchor = next;
  hex.nibble = 0;
  if (!changed) return;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexTypeHex(digit: string) {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.bytes.length === 0) return;
  const value = parseInt(digit, 16);
  const index = hex.cursor;
  const old = hex.bytes[index];
  if (hex.nibble === 0) {
    hexWriteByte(index, (value << 4) | (old & 0x0f));
    hex.nibble = 1;
  } else {
    hexWriteByte(index, (old & 0xf0) | value);
    hex.nibble = 0;
    if (index + 1 < hex.bytes.length) hex.cursor = index + 1;
  }
  hex.anchor = hex.cursor;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexTypeAscii(code: number) {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || hex.bytes.length === 0) return;
  const index = hex.cursor;
  hexWriteByte(index, code);
  if (index + 1 < hex.bytes.length) hex.cursor = index + 1;
  hex.anchor = hex.cursor;
  hex.nibble = 0;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexHitFromEvent(event: Event): { index: number; mode: 'hex' | 'ascii'; nibble: 0 | 1 } | null {
  const target = event.target as HTMLElement | null;
  const byteEl = target?.closest<HTMLElement>('.hex-byte, .hex-char');
  if (!byteEl || !els.hexRows!.contains(byteEl)) return null;
  const index = Number(byteEl.dataset.index);
  if (!Number.isFinite(index)) return null;
  const isAscii = byteEl.classList.contains('hex-char');
  let nibble: 0 | 1 = 0;
  if (!isAscii) {
    const nibbleAttr = target?.closest<HTMLElement>('[data-nibble]')?.dataset.nibble;
    nibble = nibbleAttr === '1' ? 1 : 0;
  }
  return { index, mode: isAscii ? 'ascii' : 'hex', nibble };
}

function hexParsePattern(mode: 'hex' | 'text', query: string): Uint8Array | null {
  if (mode === 'hex') {
    const cleaned = query.replace(/0x/gi, '').replace(/[\s,:_-]+/g, '');
    if (!cleaned || cleaned.length % 2 !== 0 || /[^0-9a-fA-F]/.test(cleaned)) return null;
    const out = new Uint8Array(cleaned.length / 2);
    for (let i = 0; i < out.length; i++) out[i] = parseInt(cleaned.slice(i * 2, i * 2 + 2), 16);
    return out;
  }
  if (!query) return null;
  return new TextEncoder().encode(query);
}

function hexFindMatches(pattern: Uint8Array): number[] {
  const bytes = state.hex.bytes;
  const matches: number[] = [];
  if (!pattern.length || pattern.length > bytes.length) return matches;
  const first = pattern[0];
  const lastStart = bytes.length - pattern.length;
  for (let i = 0; i <= lastStart && matches.length < 20000; i++) {
    if (bytes[i] !== first) continue;
    let ok = true;
    for (let j = 1; j < pattern.length; j++) {
      if (bytes[i + j] !== pattern[j]) {
        ok = false;
        break;
      }
    }
    if (ok) matches.push(i);
  }
  return matches;
}

function hexSearchStep(direction: 1 | -1) {
  const hex = state.hex;
  if (!hex.open || hex.loading || !hex.bytes.length) return;
  const query = (els.hexSearchInput as HTMLInputElement).value;
  const mode: 'hex' | 'text' = (els.hexSearchMode as HTMLSelectElement).value === 'text' ? 'text' : 'hex';
  const pattern = hexParsePattern(mode, query);
  if (!pattern) {
    hex.search = { mode, query, matches: [], current: -1, searched: false };
    hex.note = mode === 'hex'
      ? 'Enter hex bytes as pairs, e.g. 7F 45 4C 46'
      : 'Enter text to find';
    hex.noteError = true;
    renderHexEditor();
    return;
  }

  const queryChanged = hex.search.query !== query || hex.search.mode !== mode;
  if (queryChanged || !hex.search.searched) {
    const matches = hexFindMatches(pattern);
    hex.search = { mode, query, matches, current: -1, searched: true };
    if (matches.length === 0) {
      hex.note = 'Not found';
      hex.noteError = true;
      renderHexEditor();
      return;
    }
    let index = -1;
    if (direction > 0) {
      index = matches.findIndex((offset) => offset >= hex.cursor);
      if (index < 0) index = 0;
    } else {
      for (let i = matches.length - 1; i >= 0; i--) {
        if (matches[i] <= hex.cursor) {
          index = i;
          break;
        }
      }
      if (index < 0) index = matches.length - 1;
    }
    hex.search.current = index;
  } else if (hex.search.matches.length === 0) {
    hex.note = 'Not found';
    hex.noteError = true;
    renderHexEditor();
    return;
  } else {
    hex.search.current = (hex.search.current + direction + hex.search.matches.length) % hex.search.matches.length;
  }

  const matchStart = hex.search.matches[hex.search.current];
  const matchEnd = Math.min(hex.bytes.length - 1, matchStart + pattern.length - 1);
  hex.cursor = matchStart;
  hex.anchor = matchEnd;
  hex.mode = 'hex';
  hex.nibble = 0;
  hex.note = `Match at 0x${matchStart.toString(16).toUpperCase().padStart(8, '0')}`;
  hex.noteError = false;
  renderHexEditor();
  ensureHexCursorVisible();
}

function hexGotoOffset() {
  const hex = state.hex;
  if (!hex.open || hex.loading) return;
  const raw = (els.hexGoto as HTMLInputElement).value.trim().replace(/^0x/i, '').replace(/[\s_]/g, '');
  if (!/^[0-9a-fA-F]+$/.test(raw)) {
    hex.note = 'Enter a hex offset, e.g. 0x1A0';
    hex.noteError = true;
    renderHexEditor();
    return;
  }
  const offset = parseInt(raw, 16);
  if (!hex.bytes.length || !Number.isFinite(offset) || offset < 0 || offset >= hex.bytes.length) {
    const last = Math.max(0, hex.bytes.length - 1).toString(16).toUpperCase();
    hex.note = `Offset is outside the file (0x0–0x${last})`;
    hex.noteError = true;
    renderHexEditor();
    return;
  }
  hex.cursor = offset;
  hex.anchor = offset;
  hex.mode = 'hex';
  hex.nibble = 0;
  hex.note = '';
  hex.noteError = false;
  renderHexEditor();
  ensureHexCursorVisible();
  els.hexViewport!.focus();
}

async function saveHexFile() {
  const hex = state.hex;
  if (!hex.open || hex.loading || hex.saving || !hex.target || hex.modified.size === 0) return;
  const session = hex;
  const target = hex.target;
  hex.saving = true;
  hex.note = 'Saving…';
  hex.noteError = false;
  renderHexEditor();

  try {
    const dataBase64 = bytesToBase64(hex.bytes);
    if (target.kind === 'apk') {
      await invoke('apk_write_hex', { path: target.path, entry: target.entry, dataBase64 });
    } else {
      await invoke('write_hex_file', { path: target.path, dataBase64 });
    }
    if (state.hex !== session) return;
    session.original = session.bytes.slice();
    session.modified.clear();
    session.note = target.kind === 'apk' ? 'Saved into the apk archive' : '';
    session.noteError = false;
  } catch (err) {
    if (state.hex !== session) return;
    session.note = errorText(err);
    session.noteError = true;
  } finally {
    if (state.hex === session) {
      session.saving = false;
      renderHexEditor();
    }
  }
}

function openHexExternally() {
  const target = state.hex.target;
  if (!target || target.kind !== 'disk') return;
  invoke('open_image', { path: target.path }).catch((err) => alertError(err));
}

// ─── Подсветка синтаксиса ──────────────────────────────────────────────
/// У textarea нет своих спанов, поэтому текст рисует слой под ней, а
/// сама textarea показывает только каретку и выделение. Метрики слоя и
/// textarea заданы одним правилом в CSS — иначе текст уедет относительно
/// каретки.

/// Подсветка на лету стоит прохода по всему файлу, поэтому на больших
/// файлах её отключаем: там важнее не подтормаживать при вводе.
const HIGHLIGHT_MAX_CHARS = 256 * 1024;

/// Куски строки с классами. И раскраска токенами, и совпадения поиска
/// задаются такими отрезками: накладывать одну разметку на другую в
/// HTML нельзя, поэтому строка режется по границам обоих наборов сразу.
interface Span {
  start: number;
  end: number;
  cls: string;
}

/// Токенизатор для известных расширений. Для остальных файлов цвет не
/// нужен: неизвестный формат с чужой раскраской только мешает.
function tokenizerFor(path: string): ((line: string) => Span[]) | null {
  const ext = (path.split('.').pop() || '').toLowerCase();

  if (ext === 'prop' || ext === 'properties') return propSpans;
  if (ext === 'json') return jsonSpans;
  if (ext === 'xml') return xmlTokenizer();
  if (ext === 'smali') return smaliSpans;

  return null;
}

/// Smali построчный: комментарий `#`, директива `.method`, метка
/// `:cond_0`, опкод, регистры `v0`/`p1`, строки и типы. Подсветка идёт
/// по словам, а не по регулярному выражению на всю строку: строковые
/// литералы могут содержать что угодно, включая `#`.
function smaliSpans(line: string): Span[] {
  const spans: Span[] = [];
  const push = (start: number, end: number, cls: string) => {
    if (end > start) spans.push({ start, end, cls });
  };

  if (!line) return spans;
  const trimmed = line.trimStart();
  if (!trimmed) return spans;
  if (trimmed.startsWith('#')) {
    return [{ start: 0, end: line.length, cls: 'tok-comment' }];
  }

  // Комментарий начинается с `#` только вне строки.
  let codeEnd = line.length;
  let inString = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (inString) {
      if (ch === '\\') {
        i++;
        continue;
      }
      if (ch === '"') inString = false;
      continue;
    }
    if (ch === '"') {
      inString = true;
      continue;
    }
    if (ch === '#') {
      codeEnd = i;
      break;
    }
  }
  if (codeEnd < line.length) push(codeEnd, line.length, 'tok-comment');

  const delimiters = ',{}()=';
  let i = 0;
  let firstToken = true;

  while (i < codeEnd) {
    const ch = line[i];
    if (ch === ' ' || ch === '\t') {
      i++;
      continue;
    }

    if (ch === '"') {
      let end = i + 1;
      while (end < codeEnd) {
        if (line[end] === '\\') {
          end += 2;
          continue;
        }
        if (line[end] === '"') {
          end++;
          break;
        }
        end++;
      }
      end = Math.min(end, codeEnd);
      push(i, end, 'tok-string');
      i = end;
      firstToken = false;
      continue;
    }

    if (delimiters.includes(ch)) {
      push(i, i + 1, 'tok-op');
      i++;
      continue;
    }

    let end = i;
    while (end < codeEnd) {
      const c = line[end];
      if (c === ' ' || c === '\t' || delimiters.includes(c) || c === '"') break;
      end++;
    }
    if (end === i) {
      i++;
      continue;
    }

    const word = line.slice(i, end);
    const isFirst = firstToken;
    firstToken = false;
    let cls = 'tok-value';

    if (word.startsWith('.')) cls = 'tok-keyword';
    else if (word.startsWith(':')) cls = 'tok-label';
    else if (/^[vp]\d+$/.test(word)) cls = 'tok-register';
    else if (/^-?(?:0x[0-9a-fA-F]+|\d+(?:\.\d+)?[lLfFdD]?)$/.test(word)) cls = 'tok-number';
    else if (word === 'true' || word === 'false') cls = 'tok-bool';
    else if (
      /^\[*L[^;\s]+;(?:->.*)?$/.test(word)
      || /^\[+[ZBCSIJFD]$/.test(word)
      || /^L[^;]*;->.*$/.test(word)
    ) cls = 'tok-type';
    else if (isFirst) cls = 'tok-opcode';

    push(i, end, cls);
    i = end;
  }

  return spans;
}

/// XML: теги, атрибуты, строки и комментарии. Состояние ведётся между
/// строками, поэтому многострочные комментарии, CDATA, теги и значения
/// атрибутов не разваливаются на середине.
function xmlTokenizer(): (line: string) => Span[] {
  let mode: 'text' | 'comment' | 'cdata' | 'tag' = 'text';
  let quote = '';
  let tagStart = false;

  return (line: string): Span[] => {
    const spans: Span[] = [];
    const push = (start: number, end: number, cls: string) => {
      if (end > start) spans.push({ start, end, cls });
    };
    if (!line) return spans;

    let i = 0;
    while (i < line.length) {
      if (mode === 'comment') {
        const end = line.indexOf('-->', i);
        if (end < 0) {
          push(i, line.length, 'tok-comment');
          i = line.length;
          break;
        }
        push(i, end + 3, 'tok-comment');
        i = end + 3;
        mode = 'text';
        continue;
      }

      if (mode === 'cdata') {
        const end = line.indexOf(']]>', i);
        if (end < 0) {
          push(i, line.length, 'tok-string');
          i = line.length;
          break;
        }
        push(i, end + 3, 'tok-string');
        i = end + 3;
        mode = 'text';
        continue;
      }

      if (mode === 'text') {
        const lt = line.indexOf('<', i);
        const amp = line.indexOf('&', i);
        let marker = -1;
        if (lt >= 0 && (amp < 0 || lt < amp)) marker = lt;
        else if (amp >= 0) marker = amp;
        if (marker < 0) break;

        if (marker === amp) {
          const semi = line.indexOf(';', amp + 1);
          if (semi > amp && semi - amp <= 32) {
            push(amp, semi + 1, 'tok-entity');
            i = semi + 1;
          } else {
            i = amp + 1;
          }
          continue;
        }

        if (line.startsWith('<!--', lt)) {
          const end = line.indexOf('-->', lt + 4);
          if (end < 0) {
            push(lt, line.length, 'tok-comment');
            mode = 'comment';
            i = line.length;
            break;
          }
          push(lt, end + 3, 'tok-comment');
          i = end + 3;
          continue;
        }

        if (line.startsWith('<![CDATA[', lt)) {
          const end = line.indexOf(']]>', lt + 9);
          if (end < 0) {
            push(lt, line.length, 'tok-string');
            mode = 'cdata';
            i = line.length;
            break;
          }
          push(lt, end + 3, 'tok-string');
          i = end + 3;
          continue;
        }

        mode = 'tag';
        quote = '';
        tagStart = true;
        i = lt;
        continue;
      }

      if (quote) {
        const q = quote;
        let end = i;
        let closed = false;
        while (end < line.length) {
          if (line[end] === q) {
            end++;
            closed = true;
            break;
          }
          end++;
        }
        push(i, end, 'tok-string');
        if (closed) quote = '';
        i = end;
        continue;
      }

      const ch = line[i];
      if (tagStart) {
        if (ch === '<') {
          let end = i + 1;
          const prefix = line[end];
          if (prefix === '/' || prefix === '?' || prefix === '!') end++;
          push(i, end, 'tok-op');
          i = end;
          const keyword = prefix === '!' || prefix === '?';
          let nameEnd = i;
          while (nameEnd < line.length && /[A-Za-z0-9_.:-]/.test(line[nameEnd])) nameEnd++;
          if (nameEnd > i) {
            push(i, nameEnd, keyword ? 'tok-keyword' : 'tok-tag');
            i = nameEnd;
          }
          tagStart = false;
          continue;
        }
        tagStart = false;
      }

      if (ch === '"' || ch === "'") {
        const q = ch;
        let end = i + 1;
        let closed = false;
        while (end < line.length) {
          if (line[end] === q) {
            end++;
            closed = true;
            break;
          }
          end++;
        }
        push(i, end, 'tok-string');
        if (!closed) quote = q;
        i = end;
        continue;
      }

      if (ch === '>') {
        push(i, i + 1, 'tok-op');
        i++;
        mode = 'text';
        continue;
      }
      if (ch === '/' || ch === '?' || ch === '=') {
        push(i, i + 1, 'tok-op');
        i++;
        continue;
      }
      if (ch === ' ' || ch === '\t') {
        i++;
        continue;
      }

      let end = i;
      while (end < line.length) {
        const c = line[end];
        if (c === ' ' || c === '\t' || c === '=' || c === '>' || c === '/' || c === '?' || c === '"' || c === "'") break;
        end++;
      }
      if (end === i) {
        i++;
        continue;
      }
      push(i, end, 'tok-attr');
      i = end;
    }

    return spans;
  };
}

/// `.prop` — это `ключ=значение` с комментариями `#` и секциями
/// `[имя]`. Разбор построчный: свойства Android не бывают
/// многострочными, а один спан на несколько строк съехал бы по
/// вертикали.
function propSpans(line: string): Span[] {
  const trimmed = line.trimStart();
  if (!trimmed) return [];

  if (trimmed.startsWith('#') || trimmed.startsWith('!')) {
    return [{ start: 0, end: line.length, cls: 'tok-comment' }];
  }

  if (/^\[[^\]]*\]$/.test(trimmed)) {
    return [{ start: 0, end: line.length, cls: 'tok-section' }];
  }

  const eq = line.indexOf('=');
  if (eq < 0) return [{ start: 0, end: line.length, cls: 'tok-value' }];

  return [
    { start: 0, end: eq, cls: 'tok-key' },
    { start: eq, end: eq + 1, cls: 'tok-op' },
    { start: eq + 1, end: line.length, cls: 'tok-value' },
  ];
}

/// Разобранная таблица ресурсов — это json, и в нём важно отличить ключ
/// от строки: иначе правку значения не найти глазом. Разбор построчный,
/// как и у prop: многострочных строк в json не бывает, зато переносы
/// строк после запятой встречаются везде.
function jsonSpans(line: string): Span[] {
  const spans: Span[] = [];
  let i = 0;

  const push = (start: number, end: number, cls: string) => {
    if (end > start) spans.push({ start, end, cls });
  };

  while (i < line.length) {
    const ch = line[i];

    if (ch === ' ' || ch === '\t') {
      i++;
      continue;
    }

    if (ch === '"') {
      let end = i + 1;
      while (end < line.length) {
        if (line[end] === '\\') {
          end += 2;
          continue;
        }
        if (line[end] === '"') break;
        end++;
      }
      end = Math.min(end + 1, line.length);

      // Ключ — строка, за которой идёт двоеточие; всё остальное строковое
      // считается значением.
      const isKey = line.slice(end).trimStart().startsWith(':');
      push(i, end, isKey ? 'tok-key' : 'tok-value');
      i = end;
      continue;
    }

    if (ch === ':' || ch === ',' || ch === '{' || ch === '}' || ch === '[' || ch === ']') {
      push(i, i + 1, 'tok-op');
      i++;
      continue;
    }

    let end = i;
    while (end < line.length && !',:{}[]" \t'.includes(line[end])) end++;

    if (end === i) {
      i++;
      continue;
    }

    const word = line.slice(i, end);
    push(i, end, /^(true|false|null)$/.test(word) ? 'tok-bool' : 'tok-number');
    i = end;
  }

  return spans;
}

/// Печатает текст слоем подсветки, попутно размечая токены и
/// совпадения поиска. Совпадения уже посчитаны для всего файла, здесь
/// они просто разносятся по строкам.
function renderCode(text: string, tokenize: ((line: string) => Span[]) | null, find: FindState = state.find): string {
  const lines = text.split('\n');
  const out: string[] = [];
  const matches = find.matches;
  const needle = find.query.length;

  let offset = 0;
  let cursor = 0;

  for (const line of lines) {
    const lineEnd = offset + line.length;
    const spans = tokenize ? tokenize(line) : [];

    // Совпадение, начавшееся в этой строке, попадает в её куски; на
    // следующих строках курсор уже будет за ним.
    while (cursor < matches.length && matches[cursor] < lineEnd) {
      const start = matches[cursor];
      const end = start + needle;

      if (end > offset) {
        spans.push({
          start: Math.max(start, offset) - offset,
          end: Math.min(end, lineEnd) - offset,
          cls: cursor === find.current ? 'find-hit-current' : 'find-hit',
        });
      }

      cursor++;
    }

    out.push(renderSpans(line, spans));
    offset = lineEnd + 1;
  }

  return out.join('\n');
}

/// Единый кусок строки: классы всех отрезков, которые его накрывают.
/// Вложенные спаны не нужны — важны только цвета и подложки. Границы
/// берём и по началу, и по концу отрезков, иначе пробелы между токенами
/// (а в json их много) съели бы всё оформление строки.
function renderSpans(line: string, spans: Span[]): string {
  if (line.length === 0) return '';
  if (spans.length === 0) return escapeHtml(line);

  let out = '';
  let i = 0;

  while (i < line.length) {
    const classes: string[] = [];
    let next = line.length;

    for (const span of spans) {
      if (span.start > i && span.start < next) next = span.start;
      if (span.end > i && span.end < next) next = span.end;
      if (span.start <= i && span.end > i) classes.push(span.cls);
    }

    out += `<span class="${classes.join(' ')}">${escapeHtml(line.slice(i, next))}</span>`;
    i = next;
  }

  return out;
}

function renderCodeLayer() {
  const value = (els.editorArea as HTMLTextAreaElement).value;
  const tokenize = tokenizerFor(state.editor.path);

  // Подсветка токенов на лету стоит прохода по всему файлу, поэтому
  // на больших файлах её нет: там важнее не подтормаживать при вводе.
  // Совпадения поиска при этом остаются — их куски всё равно нужны.
  if (!tokenize || value.length > HIGHLIGHT_MAX_CHARS) {
    els.editorCode!.innerHTML = `${renderCode(value, null)}\n`;
  } else {
    els.editorCode!.innerHTML = `${renderCode(value, tokenize)}\n`;
  }

  renderGutter(countLines(value));
  updateEditorCaret();
}

/// Слой подсветки не прокручивается сам: textarea прокручивается, а мы
/// двигаем слой за ней, иначе текст и каретка разъедутся.
function syncHighlightScroll() {
  const area = els.editorArea as HTMLTextAreaElement;
  els.editorCode!.scrollTop = area.scrollTop;
  els.editorCode!.scrollLeft = area.scrollLeft;
  els.editorGutter!.scrollTop = area.scrollTop;
  // Подсветка активной строки живёт в координатах окна, а не текста,
  // поэтому её приходится сдвигать на прокрутку вручную.
  els.editorActiveLine!.style.transform = `translateY(-${area.scrollTop}px)`;
}

// ─── Номера строк ──────────────────────────────────────────────────────
/// Колонка номеров рисуется отдельно от текста: её ширина не должна
/// двигать содержимое при прокрутке влево, а номера должны уезжать вверх
/// вместе с текстом.

/// Сколько номеров рисуем. В `build.prop` строк сотни, но файл на
/// четыре мегабайта может содержать их десятки тысяч, и по элементу на
/// строку такой список положил бы вкладку.
const GUTTER_MAX_LINES = 50000;

let gutterLineCount = 0;

/// Число строк без `split`: подсветка уже прошла по тексту, а
/// выделять ещё и массив строк незачем.
function countLines(text: string): number {
  let lines = 1;
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) === 10) lines++;
  }
  return lines;
}

/// Номера строятся один раз на файл и только дополняются: пересобирать
/// их на каждое нажатие клавиши — лишняя работа.
function renderGutter(total: number) {
  const lines = Math.min(total, GUTTER_MAX_LINES);
  if (lines === gutterLineCount) return;

  const box = els.editorGutterNumbers!;

  if (lines < gutterLineCount) {
    for (let i = box.childElementCount; i > lines; i--) {
      box.lastElementChild!.remove();
    }
  } else {
    const frag = document.createDocumentFragment();
    for (let i = box.childElementCount; i < lines; i++) {
      const row = document.createElement('div');
      row.textContent = String(i + 1);
      frag.appendChild(row);
    }
    box.appendChild(frag);
  }

  gutterLineCount = lines;
}

/// Положение каретки: строка, колонка и отметка её строки в колонке
/// номеров и по всему тексту.
function updateEditorCaret() {
  const area = els.editorArea as HTMLTextAreaElement;
  const caret = area.selectionStart ?? 0;
  const before = area.value.slice(0, caret);
  const line = 1 + (before.match(/\n/g)?.length ?? 0);
  const column = caret - (before.lastIndexOf('\n') + 1) + 1;

  els.editorCaret!.textContent = `Ln ${line}, Col ${column}`;
  markActiveLine(line);
}

/// Строка с номером, отмеченная сейчас: держать ссылку дешевле, чем
/// искать её в колонке на каждое движение каретки.
let activeGutterRow: HTMLElement | null = null;

/// Активная строка отмечается по геометрии колонки номеров, а не по
/// `line-height` из CSS. Вычисленный `line-height` округляется, и на
/// файле в четыреста строк ошибка в два десятых пикселя на строку
/// набегала до четырёх строк: полоса уезжала всё ниже каретки.
/// Номер строки в колонке уже стоит ровно там, где строка текста,
/// поэтому его `offsetTop` и есть готовая координата.
function markActiveLine(line: number) {
  const row = els.editorGutterNumbers!.children[line - 1] as HTMLElement | undefined;
  const marker = els.editorGutterActive!;
  const band = els.editorActiveLine!;

  if (activeGutterRow) {
    activeGutterRow.classList.remove('gutter-row-active');
    activeGutterRow = null;
  }

  // Номера обрезаны на GUTTER_MAX_LINES: за их пределами строки нет,
  // и рисовать полосу не по чему.
  if (!row) {
    marker.style.height = '0px';
    band.style.height = '0px';
    return;
  }

  activeGutterRow = row;
  row.classList.add('gutter-row-active');

  const top = `${row.offsetTop}px`;
  const height = `${row.offsetHeight}px`;
  marker.style.top = top;
  marker.style.height = height;
  band.style.top = top;
  band.style.height = height;

  syncHighlightScroll();
}

// ─── Apk: редактор dex ────────────────────────────────────────────────
/// Внутри apk лежат dex-файлы, а править их удобнее в smali. Свой
/// дизассемблер dex в приложении не нужен: разбор и сборку делает
/// APKEditor, а редактор показывает классы, подсвечивает smali и
/// собирает apk из правок.

async function refreshApkTool() {
  try {
    state.apkTool = await invoke('apk_tool') || { available: false, path: null };
  } catch (err) {
    console.error('Failed to resolve APKEditor:', err);
    state.apkTool = { available: false, path: null };
  }
}

/// Настройка APKEditor и сводка выбора в диалоге: без jar декодировать
/// и собрать dex нечем. Загрузить можно только отмеченные dex-файлы.
function renderApkToolNote() {
  const pending = state.dex.pending;
  const missing = !state.apkTool.available;
  const selectedCount = pending ? pending.selected.size : 0;
  els.apkToolNote!.classList.toggle('hidden', !missing);

  if (missing) {
    els.apkToolText!.textContent = 'APKEditor.jar not found — dex files cannot be disassembled or rebuilt.';
    els.apkDexHint!.textContent =
      'Choose APKEditor.jar above (Java 11+ must be installed), then continue.';
  } else {
    els.apkDexHint!.textContent =
      'Select the dex files to load into the editor. APKEditor disassembles classes into smali and rebuilds the apk from your edits.';
  }

  const confirm = els.btnConfirmApkDex as HTMLButtonElement;
  confirm.disabled = missing || !pending || selectedCount === 0;
  confirm.textContent = selectedCount > 1
    ? `Load ${selectedCount} dex files`
    : selectedCount === 1
      ? 'Load 1 dex file'
      : 'Load selected';
}

function updateDexPickerControls() {
  const pending = state.dex.pending;
  if (!pending) return;

  const total = pending.dexes.length;
  const allSelected = total > 0
    && pending.dexes.every((dex: any) => pending.selected.has(String(dex.name)));
  const toggle = els.btnApkDexToggle as HTMLButtonElement | null;
  if (toggle) {
    toggle.textContent = allSelected ? 'Deselect all' : 'Select all';
    toggle.disabled = total === 0;
  }
  renderApkToolNote();
}

/// Рисует список dex-файлов в модалке выбора. Состояние отметок живёт в
/// `pending.selected`, поэтому перерисовка не теряет выбор.
function renderDexPicker() {
  const pending = state.dex.pending;
  if (!pending) {
    if (els.apkDexList) els.apkDexList.innerHTML = '';
    return;
  }

  els.apkDexName!.textContent = pending.apkPath.split(/[\\/]/).pop() || pending.apkPath;
  els.apkDexList!.innerHTML = pending.dexes.map((dex: any) => {
    const name = String(dex.name);
    const checked = pending.selected.has(name);
    const decoded = dex.smaliDir ? '<span class="dex-badge">smali</span>' : '';
    const size = dex.size ? `<span class="dex-picker-meta">${formatSize(dex.size)}</span>` : '';
    return `
      <label class="dex-picker-row">
        <input type="checkbox" class="dex-picker-checkbox" value="${escapeHtml(name)}" ${checked ? 'checked' : ''} />
        <span class="dex-picker-name" title="${escapeHtml(name)}">${escapeHtml(name)}</span>
        ${decoded}
        ${size}
      </label>`;
  }).join('');

  els.apkDexList!.querySelectorAll('.dex-picker-checkbox').forEach((box) => {
    box.addEventListener('change', () => {
      const input = box as HTMLInputElement;
      const name = input.value;
      if (input.checked) pending.selected.add(name);
      else pending.selected.delete(name);
      updateDexPickerControls();
    });
  });

  updateDexPickerControls();
}

function toggleAllPendingDexes() {
  const pending = state.dex.pending;
  if (!pending) return;

  const allSelected = pending.dexes.length > 0
    && pending.dexes.every((dex: any) => pending.selected.has(String(dex.name)));
  pending.selected.clear();
  if (!allSelected) {
    for (const dex of pending.dexes) pending.selected.add(String(dex.name));
  }
  renderDexPicker();
}

/// Открывает выбор dex-файлов для apk. Если jar не найден, диалог
/// остаётся открыт с подсказкой: выбор запоминается до следующего запуска.
async function requestOpenDexEditor(apkPath: string, dexName?: string) {
  if (!state.currentProject) return;
  if (!(await confirmEditorDiscard())) return;

  let dexes: any[];
  try {
    dexes = await invoke<any[]>('apk_dex_list', {
      projectName: state.currentProject.name,
      path: apkPath,
    }) || [];
  } catch (err) {
    console.error('Failed to list dex files:', err);
    alertError(err);
    return;
  }
  if (dexes.length === 0) {
    await uiAlert('This apk has no dex files.');
    return;
  }
  if (dexName && !dexes.some((dex: any) => String(dex.name) === dexName)) {
    await uiAlert(`${dexName} was not found in ${apkPath.split(/[\\/]/).pop() || apkPath}.`);
    return;
  }

  // Клик по конкретному dex отмечает только его, а «Edit dex» — все:
  // лишние можно снять и загрузить только выбранные.
  const selected = new Set<string>(
    dexName ? [dexName] : dexes.map((dex: any) => String(dex.name)),
  );
  const pending = { apkPath, dexes, selected, primary: dexName };
  state.dex.pending = pending;
  await refreshApkTool();
  // Пока искали jar, проект могли сменить: тогда pending уже сброшен.
  if (state.dex.pending !== pending) return;

  renderDexPicker();
  els.modalApkDex!.classList.add('active');
}

async function continuePendingDexOpen() {
  const pending = state.dex.pending;
  if (!pending || !state.apkTool.available || pending.selected.size === 0) return;

  const selected = pending.dexes
    .map((dex: any) => String(dex.name))
    .filter((name: string) => pending.selected.has(name));
  if (selected.length === 0) return;

  const primary = pending.primary && pending.selected.has(pending.primary)
    ? pending.primary
    : undefined;
  state.dex.pending = null;
  els.modalApkDex!.classList.remove('active');
  await openDexEditor(pending.apkPath, selected, primary);
}

function cancelPendingDexOpen() {
  state.dex.pending = null;
  els.modalApkDex!.classList.remove('active');
  if (els.apkDexList) els.apkDexList.innerHTML = '';
}

function editDexFromExplorer() {
  const source = state.explorerSection;
  if (!source) return;

  const apkPath = source.kind === 'apk' ? source.path : source.apkPath;
  if (!apkPath) return;

  const dexName = source.kind === 'smali' ? source.dex : undefined;
  void requestOpenDexEditor(apkPath, dexName);
}

// ─── Dex editor: классы, smali и сборка apk ───────────────────────────
/// Рабочее состояние редактора dex: слева классы и поиск по коду, справа
/// smali выбранного класса. Правки копятся в `buffers` и переживают
/// переход между классами и dex-файлами; на диск они попадают по Save,
/// а в apk — по Build apk.

const DEX_CLASS_RENDER_LIMIT = 500;

let dexGutterLineCount = 0;
let dexActiveGutterRow: HTMLElement | null = null;
let dexCodeFrame = 0;
let dexSearchTimer: number | null = null;
const DEX_CLOSE_CLEANUP_MS = 240;
let dexCloseTimer = 0;
/// Token операции dex, которую свернули в фон: её локальный сценарий
/// продолжает работу, но больше не трогает UI редактора.
let dexBackgroundedToken = 0;

function dexBufferKey(dex: string, classPath: string): string {
  return `${dex}\u0000${classPath}`;
}

function splitDexBufferKey(key: string): { dex: string; classPath: string } {
  const at = key.indexOf('\u0000');
  return at < 0
    ? { dex: '', classPath: key }
    : { dex: key.slice(0, at), classPath: key.slice(at + 1) };
}

function dexBufferDirty(buffer: DexBuffer): boolean {
  return buffer.content !== buffer.saved;
}

/// Все несохранённые smali-буферы. По ним считается dirty в шапке,
/// показывается точка на вкладке dex и строится подтверждение закрытия.
function unsavedDexBuffers(): Array<{ dex: string; classPath: string; buffer: DexBuffer }> {
  const out: Array<{ dex: string; classPath: string; buffer: DexBuffer }> = [];
  for (const [key, buffer] of state.dex.buffers) {
    if (!dexBufferDirty(buffer)) continue;
    const { dex, classPath } = splitDexBufferKey(key);
    out.push({ dex, classPath, buffer });
  }
  return out;
}

function dexEditorDirty(): boolean {
  return unsavedDexBuffers().length > 0;
}

async function confirmDexDiscard(): Promise<boolean> {
  const unsaved = unsavedDexBuffers();
  if (unsaved.length === 0) return true;

  const what = unsaved.length === 1
    ? dexClassSimpleName(unsaved[0].classPath)
    : `${unsaved.length} classes`;
  return uiConfirm(`Unsaved smali edits in ${what}.\n\nDiscard them?`, {
    title: 'Unsaved changes',
    confirmLabel: 'Discard',
    danger: true,
  });
}

function dexClassSimpleName(classPath: string): string {
  const leaf = classPath.split('/').pop() || classPath;
  return leaf.replace(/\.smali$/, '');
}

function dexDescriptorForPath(classPath: string): string {
  return `L${classPath.replace(/\.smali$/, '')};`;
}

function isClassEdited(dex: string, classPath: string): boolean {
  if (state.dex.modifiedByDex.get(dex)?.has(classPath)) return true;
  const buffer = state.dex.buffers.get(dexBufferKey(dex, classPath));
  return !!buffer && dexBufferDirty(buffer);
}

function dexEditedCount(dex: string): number {
  const edited = new Set<string>(state.dex.modifiedByDex.get(dex) || []);
  for (const [key, buffer] of state.dex.buffers) {
    if (!dexBufferDirty(buffer)) continue;
    const parts = splitDexBufferKey(key);
    if (parts.dex === dex) edited.add(parts.classPath);
  }
  return edited.size;
}

function dexHasEdits(dex: string): boolean {
  return dexEditedCount(dex) > 0;
}

function markDexClassModified(dex: string, classPath: string) {
  let set = state.dex.modifiedByDex.get(dex);
  if (!set) {
    set = new Set<string>();
    state.dex.modifiedByDex.set(dex, set);
  }
  set.add(classPath);
}

function currentDexBuffer(): DexBuffer | null {
  const dex = state.dex.dex;
  const selected = state.dex.selected;
  if (!dex || !selected) return null;
  return state.dex.buffers.get(dexBufferKey(dex, selected)) || null;
}

function clearDexSearchTimer() {
  if (dexSearchTimer !== null) {
    window.clearTimeout(dexSearchTimer);
    dexSearchTimer = null;
  }
}

function resetDexFindState() {
  state.dex.find.open = false;
  state.dex.find.query = '';
  state.dex.find.matches = [];
  state.dex.find.current = -1;
  els.dexFind!.classList.add('hidden');
  (els.dexFindInput as HTMLInputElement).value = '';
  els.dexFindCount!.textContent = '0 / 0';
  els.dexFindCount!.classList.remove('none');
}

/// Очищает слои кода dex и панель поиска. Номера строк у редактора dex
/// свои: общий с файловым редактором счётчик сбил бы чужую отрисовку.
function clearDexCodeLayers() {
  if (dexCodeFrame) {
    cancelAnimationFrame(dexCodeFrame);
    dexCodeFrame = 0;
  }
  els.dexCode!.textContent = '';
  els.dexGutterNumbers!.innerHTML = '';
  els.dexActiveLine!.style.height = '0px';
  els.dexGutterActive!.style.height = '0px';
  els.dexActiveLine!.style.top = '0px';
  els.dexGutterActive!.style.top = '0px';
  dexGutterLineCount = 0;
  dexActiveGutterRow = null;
  resetDexFindState();
}

function setDexNote(text: string, tone: '' | 'error' | 'success' = '') {
  state.dex.note = text;
  state.dex.noteTone = tone;
  renderDexNote();
}

function renderDexNote() {
  els.dexNote!.textContent = state.dex.note;
  els.dexNote!.className = `dex-note${state.dex.noteTone ? ` ${state.dex.noteTone}` : ''}`;
}

function renderDexHeader() {
  if (!state.dex.open) return;
  const dex = state.dex;

  if (!dex.dex || !dex.selected) {
    els.dexClassName!.textContent = dex.classLoading && !dex.classesError ? 'Loading…' : 'No class selected';
    els.dexClassPath!.textContent = '';
    els.dexClassName!.title = '';
    return;
  }

  els.dexClassName!.textContent = dexClassSimpleName(dex.selected);
  els.dexClassName!.title = dexDescriptorForPath(dex.selected);
  els.dexClassPath!.textContent = dex.selected;
}

/// Подсветка активного режима поиска dex: классы, имена или код.
/// Кнопки живут в боковой панели и блокируются вместе с полем ввода,
/// пока dex грузится или собирается.
function renderDexModes() {
  const mode: 'classes' | DexSearchMode = state.dex.search?.mode || 'classes';
  const disabled = !state.dex.open
    || !state.dex.dex
    || state.dex.loading
    || state.dex.building
    || !!state.dex.loadingError;
  const buttons: Array<['classes' | DexSearchMode, HTMLButtonElement | null]> = [
    ['classes', els.dexModeClasses as HTMLButtonElement | null],
    ['names', els.dexModeNames as HTMLButtonElement | null],
    ['code', els.dexSearchCode as HTMLButtonElement | null],
  ];
  for (const [value, button] of buttons) {
    if (!button) continue;
    const active = mode === value;
    button.disabled = disabled;
    button.classList.toggle('active', active);
    button.setAttribute('aria-pressed', active ? 'true' : 'false');
  }
}

function renderDexChrome() {
  const dex = state.dex;
  els.dexApkName!.textContent = dex.apkName;

  const buffer = currentDexBuffer();
  const currentDirty = !!buffer && dexBufferDirty(buffer);
  const unsaved = unsavedDexBuffers().length;
  const edited = dex.dex ? dexEditedCount(dex.dex) : 0;
  const stateEl = els.dexState!;
  stateEl.classList.remove('dirty', 'busy', 'error');

  let label = 'Ready';
  if (!dex.open) {
    label = '';
  } else if (dex.loading) {
    label = 'Decoding dex…';
    stateEl.classList.add('busy');
  } else if (dex.building) {
    label = 'Building apk…';
    stateEl.classList.add('busy');
  } else if (dex.loadingError) {
    label = 'Error';
    stateEl.classList.add('error');
  } else if (dex.classesError) {
    label = 'Error';
    stateEl.classList.add('error');
  } else if (dex.saving) {
    label = 'Saving…';
    stateEl.classList.add('busy');
  } else if (dex.classLoading) {
    label = dex.dex && !dex.classesByDex.has(dex.dex) ? 'Loading classes…' : 'Loading class…';
    stateEl.classList.add('busy');
  } else if (unsaved > 0) {
    label = `${unsaved} unsaved`;
    stateEl.classList.add('dirty');
  } else if (edited > 0) {
    label = `${edited} edited`;
    stateEl.classList.add('dirty');
  } else if (buffer) {
    label = 'Saved';
  }
  stateEl.textContent = label;

  const busy = dex.loading || dex.building || dex.classLoading || dex.loadingError || !!dex.classesError;
  (els.dexSave as HTMLButtonElement).disabled = !buffer || !currentDirty || busy || dex.saving;
  (els.dexBuild as HTMLButtonElement).disabled = !dex.open || !dex.apkPath || !dex.dex || dex.loading || dex.building || dex.saving || !!dex.loadingError || !!dex.classesError;
  (els.dexArea as HTMLTextAreaElement).disabled = busy || !buffer;
  (els.dexClassFilter as HTMLInputElement).disabled = !dex.open || !dex.dex || dex.loading || dex.building || !!dex.loadingError;
  renderDexModes();
}

function renderDexTabs() {
  if (!state.dex.open || state.dex.dexes.length === 0) {
    els.dexTabs!.innerHTML = '';
    return;
  }

  els.dexTabs!.innerHTML = state.dex.dexes.map((dex: any) => {
    const active = dex.name === state.dex.dex;
    const decoded = !!dex.smaliDir;
    const edited = dexHasEdits(dex.name);
    const title = `${dex.name}${edited ? ' · edited' : ''}${decoded ? '' : ' · not decoded'}`;
    return `<button class="dex-tab${active ? ' active' : ''}" type="button" role="tab"
      aria-selected="${active}" data-dex="${escapeHtml(dex.name)}" title="${escapeHtml(title)}"
      ${decoded ? '' : 'disabled'}>
      <span>${escapeHtml(dex.name)}</span>
      ${edited ? '<span class="dex-tab-dot" aria-hidden="true"></span>' : ''}
    </button>`;
  }).join('');

  els.dexTabs!.querySelectorAll('.dex-tab').forEach((tab) => {
    const el = tab as HTMLElement;
    el.addEventListener('click', () => {
      if (el.dataset.dex) void switchDex(el.dataset.dex);
    });
  });
}

function syncDexClassRowDirty() {
  const dex = state.dex.dex;
  if (!dex) return;
  els.dexClassList!.querySelectorAll('.dex-class-row').forEach((row) => {
    const el = row as HTMLElement;
    if (!el.dataset.class) return;
    const dot = el.querySelector('.dex-class-dot');
    if (dot) dot.classList.toggle('modified', isClassEdited(dex, el.dataset.class));
  });
}

function renderDexSidebar(keepScroll = false) {
  const list = els.dexClassList!;
  const scrollTop = keepScroll ? list.scrollTop : 0;
  renderDexSidebarInner();
  list.scrollTop = scrollTop;
}

function renderDexSidebarInner() {
  const dex = state.dex.dex;
  const search = state.dex.search;
  const list = els.dexClassList!;
  const meta = els.dexClassMeta!;
  const filterInput = els.dexClassFilter as HTMLInputElement;

  renderDexModes();

  if (!state.dex.open) {
    meta.textContent = '';
    list.innerHTML = '';
    return;
  }

  if (search) {
    const names = search.mode === 'names';
    filterInput.placeholder = names
      ? 'Search class / method names in this dex…'
      : 'Search code in this dex…';

    const query = search.query.trim();
    if (search.error) {
      meta.textContent = 'Search failed';
    } else if (search.loading) {
      meta.textContent = query
        ? (names ? 'Searching names…' : 'Searching…')
        : (names ? `Search names in ${dex}` : `Search code in ${dex}`);
    } else if (!query) {
      meta.textContent = names ? `Search names in ${dex}` : `Search code in ${dex}`;
    } else if (names) {
      const classHits = search.hits.filter((hit: any) => hit.kind === 'class').length;
      const methodHits = search.hits.filter((hit: any) => hit.kind === 'method').length;
      const suffix = search.hits.length === 1 ? '' : 'es';
      const parts: string[] = [];
      if (classHits > 0) parts.push(`${classHits} class${classHits === 1 ? '' : 'es'}`);
      if (methodHits > 0) parts.push(`${methodHits} method${methodHits === 1 ? '' : 's'}`);
      meta.textContent = `${search.hits.length}${search.truncated ? '+' : ''} match${suffix}${parts.length ? ` · ${parts.join(' · ')}` : ''}`;
    } else {
      const suffix = search.hits.length === 1 ? '' : 'es';
      const files = search.filesScanned === 1 ? 'file' : 'files';
      meta.textContent = `${search.hits.length}${search.truncated ? '+' : ''} match${suffix} in ${search.filesScanned} ${files}`;
    }

    if (!query) {
      list.innerHTML = `<div class="dex-class-empty">${names
        ? 'Type a class or method name to search across this dex'
        : 'Type a method, field or string to search across this dex'}</div>`;
      return;
    }
    if (search.loading) {
      list.innerHTML = '<div class="dex-class-empty">Searching…</div>';
      return;
    }
    if (search.error) {
      list.innerHTML = `<div class="dex-class-empty">${escapeHtml(search.error)}</div>`;
      return;
    }
    if (search.hits.length === 0) {
      list.innerHTML = `<div class="dex-class-empty">No matches for "${escapeHtml(query)}"</div>`;
      return;
    }

    list.innerHTML = search.hits.map((hit: any) => {
      const selected = state.dex.selected === hit.classPath ? ' selected' : '';
      const line = Number(hit.line) || 1;
      if (names) {
        const kind = hit.kind === 'method' ? 'method' : 'class';
        const name = hit.name
          || (kind === 'class' ? dexClassSimpleName(hit.classPath) : hit.descriptor || hit.classPath);
        const declaration = String(hit.text || '')
          .replace(/^\.method\s+/, '')
          .replace(/^\.class\s+/, '');
        const secondary = kind === 'method'
          ? `${dexClassSimpleName(hit.classPath)} · ${declaration}`
          : `${hit.descriptor || dexDescriptorForPath(hit.classPath)}${declaration ? ` · ${declaration}` : ''}`;
        const title = kind === 'method'
          ? `${hit.descriptor || dexDescriptorForPath(hit.classPath)}\n${String(hit.text || '')}`
          : `${hit.descriptor || dexDescriptorForPath(hit.classPath)}`;
        return `<button class="dex-class-row symbol-hit hit ${kind}${selected}" type="button"
          data-class="${escapeHtml(hit.classPath)}" data-line="${line}" title="${escapeHtml(title)}">
          <span class="dex-hit-line">${line}</span>
          <span class="dex-class-text">
            <span class="dex-class-simple"><span class="dex-hit-kind ${kind}">${kind}</span>${escapeHtml(name)}</span>
            <span class="dex-hit-preview">${escapeHtml(secondary)}</span>
          </span>
        </button>`;
      }
      return `<button class="dex-class-row hit${selected}" type="button"
        data-class="${escapeHtml(hit.classPath)}" data-line="${line}">
        <span class="dex-hit-line">${line}</span>
        <span class="dex-class-text">
          <span class="dex-class-simple">${escapeHtml(hit.descriptor || hit.classPath)}</span>
          <span class="dex-hit-preview">${escapeHtml(hit.text || '')}</span>
        </span>
      </button>`;
    }).join('') + (search.truncated
      ? '<div class="dex-class-more">Showing the first matches — refine the query to see more</div>'
      : '');

    list.querySelectorAll('.dex-class-row.hit').forEach((row) => {
      const el = row as HTMLElement;
      el.addEventListener('click', () => {
        if (!el.dataset.class) return;
        void selectDexClass(el.dataset.class, Number(el.dataset.line) || 1);
      });
    });
    return;
  }

  filterInput.placeholder = 'Filter classes…';

  if (!dex) {
    meta.textContent = '';
    list.innerHTML = '';
    return;
  }

  if (!state.dex.classesByDex.has(dex)) {
    if (state.dex.classesError) {
      meta.textContent = 'Could not load classes';
      list.innerHTML = `<div class="dex-class-empty">${escapeHtml(state.dex.classesError)}</div>`;
    } else {
      meta.textContent = 'Loading classes…';
      list.innerHTML = '<div class="dex-class-empty">Loading classes…</div>';
    }
    return;
  }

  const classes: any[] = state.dex.classesByDex.get(dex) || [];
  const needle = state.dex.filter.trim().toLowerCase();
  const filtered = !needle ? classes : classes.filter((item: any) => {
    const haystack = `${item.descriptor || ''} ${item.package || ''}.${item.name || ''} ${item.path || ''}`.toLowerCase();
    return haystack.includes(needle);
  });
  const edited = dexEditedCount(dex);

  let metaText = '';
  if (classes.length === 0) metaText = 'No classes';
  else if (needle) metaText = `${filtered.length} of ${classes.length} classes`;
  else metaText = `${classes.length} class${classes.length === 1 ? '' : 'es'}`;
  if (edited > 0) metaText += ` · ${edited} edited`;
  meta.textContent = metaText;

  if (classes.length === 0) {
    list.innerHTML = '<div class="dex-class-empty">No classes found in this dex</div>';
    return;
  }
  if (filtered.length === 0) {
    list.innerHTML = `<div class="dex-class-empty">No classes match "${escapeHtml(state.dex.filter.trim())}"</div>`;
    return;
  }

  const shown = filtered.slice(0, DEX_CLASS_RENDER_LIMIT);
  const rows = shown.map((item: any) => {
    const selected = state.dex.selected === item.path ? ' selected' : '';
    const modified = isClassEdited(dex, item.path) ? ' modified' : '';
    return `<button class="dex-class-row${selected}" type="button"
      data-class="${escapeHtml(item.path)}" title="${escapeHtml(item.descriptor || item.path)}">
      <span class="dex-class-dot${modified}"></span>
      <span class="dex-class-text">
        <span class="dex-class-simple">${escapeHtml(item.name || dexClassSimpleName(item.path))}</span>
        <span class="dex-class-pkg">${escapeHtml(item.package || '')}</span>
      </span>
    </button>`;
  }).join('');
  const more = filtered.length > shown.length
    ? `<div class="dex-class-more">Showing ${shown.length} of ${filtered.length} classes — type to narrow the list</div>`
    : '';
  list.innerHTML = rows + more;

  list.querySelectorAll('.dex-class-row').forEach((row) => {
    const el = row as HTMLElement;
    el.addEventListener('click', () => {
      if (el.dataset.class) void selectDexClass(el.dataset.class);
    });
  });
}

function renderDexLoading() {
  const dex = state.dex;
  const loader = els.dexLoading!;
  if (!dex.open) {
    loader.classList.add('hidden');
    loader.classList.remove('error');
    return;
  }

  let visible = false;
  let error = false;
  let title = '';
  let desc = '';
  let progress: number | null = null;

  if (dex.loadingError) {
    visible = true;
    error = true;
    title = dex.loadingTitle || 'Could not open the dex editor';
    desc = dex.loadingDesc;
  } else if (dex.building) {
    visible = true;
    title = 'Building apk…';
    desc = dex.loadingDesc || 'Packing smali back into dex and replacing the apk…';
    progress = dex.progress;
  } else if (dex.loading) {
    visible = true;
    title = dex.loadingTitle || 'Loading…';
    desc = dex.loadingDesc;
    progress = dex.progress;
  }

  loader.classList.toggle('hidden', !visible);
  loader.classList.toggle('error', error);
  const canBackground = visible && !error && dex.backgroundable && (dex.loading || dex.building);
  loader.classList.toggle('backgroundable', canBackground);
  els.dexLoadingBackground?.classList.toggle('hidden', !canBackground);
  els.dexLoadingClose?.classList.toggle('hidden', !error);
  if (!visible) return;

  els.dexLoadingTitle!.textContent = title;
  els.dexLoadingDesc!.textContent = desc;

  const progressEl = els.dexLoadingProgress;
  const barEl = els.dexLoadingProgressBar as HTMLElement | null;
  const showProgress = !error && progress !== null;
  progressEl?.classList.toggle('hidden', !showProgress);
  if (barEl) {
    if (showProgress) {
      const value = Math.max(0, Math.min(100, progress as number));
      barEl.style.width = `${value}%`;
      progressEl?.setAttribute('aria-valuenow', String(Math.round(value)));
    } else {
      barEl.style.width = '0%';
      progressEl?.removeAttribute('aria-valuenow');
    }
  }
}

function cancelDexCloseCleanup() {
  if (dexCloseTimer) {
    window.clearTimeout(dexCloseTimer);
    dexCloseTimer = 0;
  }
}

function showDexOverlay() {
  cancelDexCloseCleanup();
  const overlay = els.dexOverlay!;
  overlay.classList.remove('active');
  void overlay.offsetHeight;
  overlay.classList.add('active');
}

/// Сбрасывает состояние и прячет окно dex. DOM очищается отдельно:
/// при закрытии он должен остаться видимым, пока окно гаснет.
function resetDexEditorState() {
  const token = state.dex.token + 1;
  clearDexSearchTimer();
  state.dex = { ...emptyDexState(), token };
  if (dexCodeFrame) {
    cancelAnimationFrame(dexCodeFrame);
    dexCodeFrame = 0;
  }

  els.dexOverlay!.classList.remove('active');
  els.modalApkDex!.classList.remove('active');
}

function clearDexEditorDom() {
  els.dexClassList!.scrollTop = 0;
  const area = els.dexArea as HTMLTextAreaElement;
  area.value = '';
  area.disabled = true;
  els.dexCode!.textContent = '';
  els.dexGutterNumbers!.innerHTML = '';
  els.dexActiveLine!.style.height = '0px';
  els.dexGutterActive!.style.height = '0px';
  els.dexActiveLine!.style.top = '0px';
  els.dexGutterActive!.style.top = '0px';
  dexGutterLineCount = 0;
  dexActiveGutterRow = null;
  els.dexFind!.classList.add('hidden');
  (els.dexFindInput as HTMLInputElement).value = '';
  els.dexFindCount!.textContent = '0 / 0';
  els.dexFindCount!.classList.remove('none');
  els.dexMethodJump!.innerHTML = '<option value="">Jump to method…</option>';
  (els.dexMethodJump as HTMLSelectElement).disabled = true;
  const filter = els.dexClassFilter as HTMLInputElement;
  filter.value = '';
  filter.placeholder = 'Filter classes…';
  filter.disabled = true;
  renderDexModes();
  (els.dexSave as HTMLButtonElement).disabled = true;
  (els.dexBuild as HTMLButtonElement).disabled = true;
  els.dexTabs!.innerHTML = '';
  els.dexClassList!.innerHTML = '';
  els.dexClassMeta!.textContent = '';
  els.dexClassName!.textContent = 'No class selected';
  els.dexClassName!.title = '';
  els.dexClassPath!.textContent = '';
  els.dexCaret!.textContent = 'Ln 1, Col 1';
  els.dexApkName!.textContent = '';
  els.dexState!.textContent = '';
  els.dexState!.className = 'dex-state';
  els.dexNote!.textContent = '';
  els.dexNote!.className = 'dex-note';
  els.dexLoading!.classList.add('hidden');
  els.dexLoading!.classList.remove('error');
}

/// Полностью сбрасывает редактор dex. Вызывается при смене проекта:
/// незавершённые запросы отсекаются выросшим `token`.
function resetDexEditor() {
  cancelDexCloseCleanup();
  resetDexEditorState();
  clearDexEditorDom();
}

async function openDexEditor(apkPath: string, dexNames?: string[], primary?: string) {
  if (!state.currentProject) return;
  if (state.dex.loading || state.dex.building || state.dex.saving) return;

  const token = state.dex.token + 1;
  clearDexSearchTimer();
  const apkName = apkPath.split(/[\\/]/).pop() || apkPath;
  state.dex = {
    ...emptyDexState(),
    token,
    open: true,
    apkPath,
    apkName,
    loading: true,
    loadingTitle: 'Decoding dex files…',
    loadingDesc: 'APKEditor is disassembling the apk into smali. This runs once per apk.',
  };

  showDexOverlay();
  renderDexChrome();
  renderDexTabs();
  renderDexSidebar();
  renderDexHeader();
  renderDexNote();
  renderDexLoading();

  const projectName = state.currentProject.name;

  const current = () => token === state.dex.token && state.dex.open;
  const backgrounded = () => dexBackgroundedToken === token;

  try {
    let dexes: any[] = await invoke<any[]>('apk_dex_list', { projectName, path: apkPath }) || [];
    if (!current()) return;
    if (dexes.length === 0) throw new Error('This apk has no dex files.');

    const wantedNames = Array.isArray(dexNames) && dexNames.length > 0
      ? dexNames.map(String)
      : dexes.map((dex) => String(dex.name));
    const knownNames = new Set(dexes.map((dex) => String(dex.name)));
    const missingName = wantedNames.find((name) => !knownNames.has(name));
    if (missingName) throw new Error(`${missingName} was not found in ${apkName}.`);

    const wantedSet = new Set(wantedNames);
    let chosen = dexes.filter((dex) => wantedSet.has(String(dex.name)));
    if (chosen.length === 0) throw new Error('Select at least one dex file.');

    const needDecode = chosen.some((dex) => !dex.smaliDir);
    if (needDecode) {
      // APKEditor разбирает apk целиком, но в редакторе показываем и
      // грузим только выбранные dex-файлы.
      state.dex.backgroundable = true;
      state.dex.loadingDesc = 'Decoding dex files with APKEditor…';
      renderDexLoading();

      await invoke('apk_disassemble', {
        projectName,
        path: apkPath,
        dexes: chosen.map((dex) => String(dex.name)),
      }, {
        restore: () => restoreDexTask(projectName, apkPath, Array.from(wantedSet), primary),
        restoreLabel: 'Open dex editor',
        restoreWhenDone: true,
        onTask: (id) => {
          if (current()) state.dex.activeTaskId = id;
        },
        onSettled: (ok) => {
          if (backgrounded() && ok) void refreshExplorerSources();
        },
      });
      if (backgrounded()) return;
      if (!current()) return;
      state.dex.backgroundable = false;
      state.dex.activeTaskId = null;
      renderDexLoading();

      dexes = await invoke<any[]>('apk_dex_list', { projectName, path: apkPath }) || [];
      if (!current()) return;
      chosen = dexes.filter((dex) => wantedSet.has(String(dex.name)));
    }

    const decoded = chosen.filter((dex) => !!dex.smaliDir);
    if (decoded.length === 0) {
      throw new Error('APKEditor finished without producing smali classes for the selected dex files.');
    }
    const primaryName = primary && wantedSet.has(primary) ? primary : '';
    if (primaryName && !decoded.some((dex) => String(dex.name) === primaryName)) {
      throw new Error(`APKEditor could not decode ${primaryName}.`);
    }

    const initial = primaryName || String(decoded[0].name);
    state.dex.dexes = chosen;
    state.dex.dex = initial;
    state.dex.loading = false;
    state.dex.classLoading = true;
    renderDexLoading();
    renderDexTabs();
    renderDexHeader();
    renderDexSidebar();
    renderDexChrome();
    // В проводнике могли ещё не знать о новых smali-папках.
    void refreshExplorerSources();

    await loadDexClassesForCurrent();
  } catch (err) {
    if (!current()) return;
    state.dex.activeTaskId = null;
    if (isCancelledError(err)) {
      state.dex.loading = false;
      state.dex.building = false;
      state.dex.loadingError = false;
      resetDexEditor();
      return;
    }
    console.error('Failed to open dex editor:', err);
    state.dex.loading = false;
    state.dex.classLoading = false;
    state.dex.loadingError = true;
    state.dex.loadingTitle = 'Could not open the dex editor';
    state.dex.loadingDesc = errorText(err);
    renderDexLoading();
    renderDexChrome();
  }
}

/// Прячет окно dex, оставляя разбор или сборку идти в фоне. Локальный
/// сценарий продолжает работу по захваченному token, а результат
/// появится в доке задач.
function backgroundDexOperation() {
  const dex = state.dex;
  if (!dex.open || !dex.backgroundable || (!dex.loading && !dex.building)) return;
  dexBackgroundedToken = dex.token;
  cancelDexCloseCleanup();
  resetDexEditorState();
  dexCloseTimer = window.setTimeout(() => {
    dexCloseTimer = 0;
    if (state.dex.open) return;
    clearDexEditorDom();
  }, DEX_CLOSE_CLEANUP_MS);
  if (state.currentView === 'explorer' && state.currentProject && !editorDirty()) {
    void refreshExplorerSources();
  }
  revealTaskDock();
}

function restoreDexTask(projectName: string, apkPath: string, dexes?: string[], primary?: string) {
  if (!state.currentProject || state.currentProject.name !== projectName) {
    void uiAlert(`Open the project “${projectName}” to return to this task.`);
    return;
  }
  if (state.dex.open) return;
  void openDexEditor(apkPath, dexes, primary);
}

async function closeDexEditor() {
  if (!state.dex.open) return;
  if (state.dex.loading || state.dex.building || state.dex.saving) return;
  if (!(await confirmDexDiscard())) return;

  cancelDexCloseCleanup();
  resetDexEditorState();
  // Содержимое остаётся на месте, пока окно плавно гаснет; чистим DOM
  // после завершения перехода (или при следующем открытии).
  dexCloseTimer = window.setTimeout(() => {
    dexCloseTimer = 0;
    if (state.dex.open) return;
    clearDexEditorDom();
  }, DEX_CLOSE_CLEANUP_MS);
  if (state.currentView === 'explorer' && state.currentProject && !editorDirty()) {
    void refreshExplorerSources();
  }
}

async function loadDexClassesForCurrent() {
  const dex = state.dex.dex;
  if (!state.dex.open || !dex) return;

  const token = state.dex.token;
  const seq = ++state.dex.classSeq;
  state.dex.classLoading = true;
  state.dex.classesError = '';
  renderDexChrome();
  renderDexHeader();
  renderDexSidebar();

  try {
    const result = await invoke<any>('apk_dex_classes', {
      projectName: state.currentProject?.name,
      path: state.dex.apkPath,
      dex,
    });
    if (token !== state.dex.token || seq !== state.dex.classSeq || state.dex.dex !== dex) return;

    const classes = Array.isArray(result?.classes) ? result.classes : [];
    const modified = new Set<string>(Array.isArray(result?.modified) ? result.modified : []);
    state.dex.classesByDex.set(dex, classes);
    state.dex.modifiedByDex.set(dex, modified);
    renderDexTabs();
    renderDexSidebar();

    const remembered = state.dex.selectedByDex.get(dex) || '';
    const hasRemembered = !!remembered
      && (classes.some((item: any) => item.path === remembered)
        || state.dex.buffers.has(dexBufferKey(dex, remembered)));
    const target = hasRemembered ? remembered : (classes[0]?.path || '');

    if (target) {
      await selectDexClass(target);
    } else {
      state.dex.classLoading = false;
      state.dex.selected = '';
      renderDexHeader();
      renderDexChrome();
      renderDexSidebar();
    }
  } catch (err) {
    if (token !== state.dex.token || seq !== state.dex.classSeq || state.dex.dex !== dex) return;
    state.dex.classLoading = false;
    state.dex.classesError = errorText(err);
    setDexNote(errorText(err), 'error');
    renderDexChrome();
    renderDexHeader();
    renderDexSidebar();
  }
}

async function switchDex(name: string) {
  if (!state.dex.open || !name || state.dex.dex === name) return;
  if (state.dex.loading || state.dex.building) return;

  const entry = state.dex.dexes.find((dex: any) => dex.name === name);
  if (!entry || !entry.smaliDir) return;

  clearDexSearchTimer();
  state.dex.searchSeq++;
  state.dex.dex = name;
  state.dex.selected = '';
  state.dex.filter = '';
  state.dex.search = null;
  state.dex.classesError = '';
  state.dex.classLoading = false;
  state.dex.classSeq++;
  setDexNote('', '');

  const filter = els.dexClassFilter as HTMLInputElement;
  filter.value = '';
  filter.placeholder = 'Filter classes…';
  els.dexClassList!.scrollTop = 0;

  const area = els.dexArea as HTMLTextAreaElement;
  area.value = '';
  area.disabled = true;
  clearDexCodeLayers();
  els.dexMethodJump!.innerHTML = '<option value="">Jump to method…</option>';
  (els.dexMethodJump as HTMLSelectElement).disabled = true;
  els.dexCaret!.textContent = 'Ln 1, Col 1';

  renderDexTabs();
  renderDexHeader();
  renderDexChrome();
  renderDexSidebar();
  await loadDexClassesForCurrent();
}

function renderDexMethodJump(content: string) {
  const select = els.dexMethodJump as HTMLSelectElement;
  const methods: Array<{ line: number; label: string }> = [];
  const lines = content.split('\n');

  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trimStart();
    if (!trimmed.startsWith('.method ')) continue;
    const signature = trimmed.slice('.method '.length).trim();
    methods.push({ line: i + 1, label: `L${i + 1} · ${signature || 'method'}` });
  }

  select.innerHTML = '<option value="">Jump to method…</option>' + methods
    .map((method) => `<option value="${method.line}">${escapeHtml(method.label)}</option>`)
    .join('');
  select.disabled = methods.length === 0;
}

function jumpDexToLine(line: number) {
  const area = els.dexArea as HTMLTextAreaElement;
  if (area.disabled || !area.value || !Number.isFinite(line)) return;

  const lines = area.value.split('\n');
  const target = Math.max(1, Math.min(lines.length, Math.floor(line)));
  let offset = 0;
  for (let i = 0; i < target - 1; i++) offset += lines[i].length + 1;

  area.focus();
  area.setSelectionRange(offset, offset);
  updateDexCaret();

  const row = els.dexGutterNumbers!.children[target - 1] as HTMLElement | undefined;
  if (row) {
    area.scrollTop = Math.max(0, row.offsetTop - area.clientHeight / 3);
    syncDexHighlightScroll();
  }
}

function activateDexBuffer(classPath: string, buffer: DexBuffer, line?: number) {
  const area = els.dexArea as HTMLTextAreaElement;
  clearDexCodeLayers();
  state.dex.classLoading = false;
  area.disabled = false;
  area.value = buffer.content;
  area.scrollTop = 0;
  area.scrollLeft = 0;

  renderDexHeader();
  renderDexMethodJump(buffer.content);
  renderDexCodeLayer();

  if (line && line > 0) {
    jumpDexToLine(line);
  } else {
    area.setSelectionRange(0, 0);
    updateDexCaret();
    syncDexHighlightScroll();
    area.focus();
  }
  renderDexChrome();
}

async function selectDexClass(classPath: string, line?: number) {
  const dex = state.dex.dex;
  if (!state.dex.open || !dex || !classPath) return;

  const token = state.dex.token;
  const key = dexBufferKey(dex, classPath);
  const existing = state.dex.buffers.get(key);
  const area = els.dexArea as HTMLTextAreaElement;

  const alreadyShown = !!existing
    && state.dex.selected === classPath
    && !state.dex.classLoading
    && !area.disabled
    && area.value === existing.content;
  if (alreadyShown) {
    if (line && line > 0) jumpDexToLine(line);
    else area.focus();
    return;
  }

  const seq = ++state.dex.classSeq;
  state.dex.selected = classPath;
  state.dex.selectedByDex.set(dex, classPath);
  setDexNote('', '');
  renderDexHeader();
  renderDexSidebar(true);

  if (existing) {
    state.dex.classLoading = false;
    activateDexBuffer(classPath, existing, line);
    renderDexSidebar(true);
    return;
  }

  state.dex.classLoading = true;
  clearDexCodeLayers();
  area.value = '';
  area.disabled = true;
  els.dexMethodJump!.innerHTML = '<option value="">Jump to method…</option>';
  (els.dexMethodJump as HTMLSelectElement).disabled = true;
  els.dexCaret!.textContent = 'Ln 1, Col 1';
  setDexNote('Reading class…', '');
  renderDexChrome();
  renderDexHeader();
  renderDexSidebar(true);

  try {
    const file = await invoke<any>('apk_dex_class_read', {
      projectName: state.currentProject?.name,
      path: state.dex.apkPath,
      dex,
      classPath,
    });
    if (token !== state.dex.token || seq !== state.dex.classSeq || state.dex.dex !== dex || state.dex.selected !== classPath) {
      return;
    }

    const content = typeof file?.content === 'string' ? file.content : '';
    const buffer: DexBuffer = { content, saved: content };
    state.dex.buffers.set(key, buffer);
    state.dex.classLoading = false;
    setDexNote('', '');
    activateDexBuffer(classPath, buffer, line);
    renderDexSidebar(true);
  } catch (err) {
    if (token !== state.dex.token || seq !== state.dex.classSeq || state.dex.dex !== dex || state.dex.selected !== classPath) {
      return;
    }
    state.dex.classLoading = false;
    area.disabled = true;
    setDexNote(errorText(err), 'error');
    renderDexChrome();
    renderDexHeader();
    renderDexSidebar(true);
  }
}

// ─── Dex editor: отрисовка smali и поиск по классу ────────────────────

function renderDexCodeLayer() {
  if (!state.dex.open) return;
  const value = (els.dexArea as HTMLTextAreaElement).value;
  const tokenize = value.length <= HIGHLIGHT_MAX_CHARS ? smaliSpans : null;
  els.dexCode!.innerHTML = `${renderCode(value, tokenize, state.dex.find)}\n`;
  renderDexGutter(countLines(value));
  updateDexCaret();
}

function scheduleDexCodeLayer() {
  if (dexCodeFrame) return;
  dexCodeFrame = requestAnimationFrame(() => {
    dexCodeFrame = 0;
    renderDexCodeLayer();
  });
}

function syncDexHighlightScroll() {
  const area = els.dexArea as HTMLTextAreaElement;
  els.dexCode!.scrollTop = area.scrollTop;
  els.dexCode!.scrollLeft = area.scrollLeft;
  els.dexGutter!.scrollTop = area.scrollTop;
  els.dexActiveLine!.style.transform = `translateY(-${area.scrollTop}px)`;
}

function renderDexGutter(total: number) {
  const lines = Math.min(total, GUTTER_MAX_LINES);
  if (lines === dexGutterLineCount) return;

  const box = els.dexGutterNumbers!;
  if (lines < dexGutterLineCount) {
    for (let i = box.childElementCount; i > lines; i--) {
      box.lastElementChild!.remove();
    }
  } else {
    const frag = document.createDocumentFragment();
    for (let i = box.childElementCount; i < lines; i++) {
      const row = document.createElement('div');
      row.textContent = String(i + 1);
      frag.appendChild(row);
    }
    box.appendChild(frag);
  }
  dexGutterLineCount = lines;
}

function updateDexCaret() {
  const area = els.dexArea as HTMLTextAreaElement;
  const caret = area.selectionStart ?? 0;
  const before = area.value.slice(0, caret);
  const line = 1 + (before.match(/\n/g)?.length ?? 0);
  const column = caret - (before.lastIndexOf('\n') + 1) + 1;

  els.dexCaret!.textContent = `Ln ${line}, Col ${column}`;
  markDexActiveLine(line);
}

function markDexActiveLine(line: number) {
  const row = els.dexGutterNumbers!.children[line - 1] as HTMLElement | undefined;
  const marker = els.dexGutterActive!;
  const band = els.dexActiveLine!;

  if (dexActiveGutterRow) {
    dexActiveGutterRow.classList.remove('gutter-row-active');
    dexActiveGutterRow = null;
  }

  if (!row) {
    marker.style.height = '0px';
    band.style.height = '0px';
    return;
  }

  dexActiveGutterRow = row;
  row.classList.add('gutter-row-active');
  const top = `${row.offsetTop}px`;
  const height = `${row.offsetHeight}px`;
  marker.style.top = top;
  marker.style.height = height;
  band.style.top = top;
  band.style.height = height;
  syncDexHighlightScroll();
}

function openDexFind() {
  if (!state.dex.open || (els.dexArea as HTMLTextAreaElement).disabled) return;
  const area = els.dexArea as HTMLTextAreaElement;
  const input = els.dexFindInput as HTMLInputElement;
  const selected = area.value.slice(area.selectionStart, area.selectionEnd);
  if (selected && !selected.includes('\n')) input.value = selected;

  state.dex.find.open = true;
  els.dexFind!.classList.remove('hidden');
  input.focus();
  input.select();
  updateDexFind();
}

function closeDexFind() {
  if (!state.dex.find.open) return;
  resetDexFindState();
  const area = els.dexArea as HTMLTextAreaElement;
  if (!area.disabled) area.focus();
  renderDexCodeLayer();
}

function updateDexFind(anchor = -1) {
  if (!state.dex.find.open) return;
  const query = (els.dexFindInput as HTMLInputElement).value;
  state.dex.find.query = query;
  const text = (els.dexArea as HTMLTextAreaElement).value;
  state.dex.find.matches = query ? findMatches(text, query) : [];
  state.dex.find.current = state.dex.find.matches.length ? 0 : -1;

  if (anchor >= 0) {
    const nearest = state.dex.find.matches.findIndex((at) => at >= anchor);
    state.dex.find.current = nearest >= 0 ? nearest : 0;
  }

  renderDexFindCount();
  renderDexCodeLayer();
  revealDexMatch();
}

function renderDexFindCount() {
  const total = state.dex.find.matches.length;
  const label = els.dexFindCount!;
  if (total === 0) {
    label.textContent = state.dex.find.query ? 'No results' : '0 / 0';
    label.classList.add('none');
    return;
  }
  label.classList.remove('none');
  label.textContent = `${state.dex.find.current + 1} / ${total}`;
}

function gotoDexMatch(step: number) {
  const total = state.dex.find.matches.length;
  if (total === 0) return;
  state.dex.find.current = (state.dex.find.current + step + total) % total;
  renderDexFindCount();
  renderDexCodeLayer();
  revealDexMatch();
}

function revealDexMatch() {
  if (state.dex.find.current < 0) return;
  const area = els.dexArea as HTMLTextAreaElement;
  const start = state.dex.find.matches[state.dex.find.current];
  const end = start + state.dex.find.query.length;
  area.setSelectionRange(start, end);
  updateDexCaret();

  const line = 1 + (area.value.slice(0, start).match(/\n/g)?.length ?? 0);
  const row = els.dexGutterNumbers!.children[line - 1] as HTMLElement | undefined;
  if (!row) return;
  area.scrollTop = Math.max(0, row.offsetTop - area.clientHeight / 3);
  syncDexHighlightScroll();
}

// ─── Dex editor: поиск по классам, именам и коду dex ──────────────────

function exitDexSearch() {
  clearDexSearchTimer();
  state.dex.searchSeq++;
  const query = state.dex.search?.query || '';
  state.dex.search = null;
  state.dex.filter = query;
  const input = els.dexClassFilter as HTMLInputElement;
  input.value = query;
  input.placeholder = 'Filter classes…';
  renderDexSidebar();
  input.focus();
}

function switchDexSearchMode(mode: 'classes' | DexSearchMode) {
  if (!state.dex.open || !state.dex.dex || state.dex.loading || state.dex.building) return;
  const input = els.dexClassFilter as HTMLInputElement;
  const currentMode: 'classes' | DexSearchMode = state.dex.search?.mode || 'classes';
  if (currentMode === mode) {
    input.focus();
    return;
  }

  const query = state.dex.search ? state.dex.search.query : input.value;
  clearDexSearchTimer();
  state.dex.searchSeq++;

  if (mode === 'classes') {
    state.dex.search = null;
    state.dex.filter = query;
    input.value = query;
    renderDexSidebar();
    input.focus();
    return;
  }

  state.dex.filter = '';
  state.dex.search = {
    mode,
    query,
    hits: [],
    filesScanned: 0,
    truncated: false,
    loading: false,
    error: '',
  };
  renderDexSidebar();
  input.focus();
  if (query.trim()) {
    scheduleDexSearch();
  } else {
    input.select();
  }
}

function scheduleDexSearch() {
  const search = state.dex.search;
  if (!search) return;

  clearDexSearchTimer();
  state.dex.searchSeq++;
  const query = search.query.trim();
  search.error = '';
  search.truncated = false;
  search.filesScanned = 0;
  search.hits = [];

  if (!query) {
    search.loading = false;
    renderDexSidebar();
    return;
  }

  search.loading = true;
  renderDexSidebar();
  dexSearchTimer = window.setTimeout(() => {
    dexSearchTimer = null;
    void runDexSearch();
  }, 260);
}

async function runDexSearch() {
  const search = state.dex.search;
  if (!search) return;
  const query = search.query.trim();
  if (!query) return;

  const token = state.dex.token;
  const dex = state.dex.dex;
  const apkPath = state.dex.apkPath;
  const seq = ++state.dex.searchSeq;
  search.loading = true;
  search.error = '';
  renderDexSidebar();

  try {
    const result = await invoke<any>('apk_dex_search', {
      projectName: state.currentProject?.name,
      path: apkPath,
      dex,
      query,
      mode: search.mode,
    });
    if (token !== state.dex.token || seq !== state.dex.searchSeq || state.dex.search !== search || state.dex.dex !== dex) {
      return;
    }
    search.hits = Array.isArray(result?.hits) ? result.hits : [];
    search.filesScanned = Number(result?.filesScanned) || 0;
    search.truncated = !!result?.truncated;
    search.loading = false;
    renderDexSidebar();
  } catch (err) {
    if (token !== state.dex.token || seq !== state.dex.searchSeq || state.dex.search !== search || state.dex.dex !== dex) {
      return;
    }
    search.hits = [];
    search.loading = false;
    search.error = errorText(err);
    renderDexSidebar();
  }
}

// ─── Dex editor: сохранение и сборка apk ──────────────────────────────

async function saveDexClass() {
  const dex = state.dex.dex;
  const selected = state.dex.selected;
  if (!state.dex.open || !dex || !selected) return;
  if (state.dex.loading || state.dex.building || state.dex.saving || state.dex.classLoading) return;

  const buffer = state.dex.buffers.get(dexBufferKey(dex, selected));
  if (!buffer || !dexBufferDirty(buffer)) return;

  const token = state.dex.token;
  const content = buffer.content;
  state.dex.saving = true;
  setDexNote('Saving class…', '');
  renderDexChrome();

  try {
    await invoke('apk_dex_class_write', {
      projectName: state.currentProject?.name,
      path: state.dex.apkPath,
      dex,
      classPath: selected,
      content,
    });
    if (token !== state.dex.token) return;

    buffer.saved = content;
    markDexClassModified(dex, selected);
    if (state.dex.dex === dex && state.dex.selected === selected) {
      if (dexBufferDirty(buffer)) {
        setDexNote('Saved earlier version — current changes are still unsaved.', '');
      } else {
        setDexNote(`Saved ${dexClassSimpleName(selected)}`, 'success');
      }
    }
  } catch (err) {
    if (token !== state.dex.token) return;
    setDexNote(errorText(err), 'error');
  } finally {
    if (token === state.dex.token) {
      state.dex.saving = false;
      renderDexChrome();
      renderDexTabs();
      renderDexSidebar(true);
    }
  }
}

interface PendingDexSave {
  dex: string;
  classPath: string;
  content: string;
  buffer: DexBuffer;
}

/// Сохраняет заранее снятые несохранённые smali-буферы по очереди.
/// Ошибка на любом классе прерывает сборку: собрать apk из половины
/// правок нельзя. Все параметры захвачены заранее, чтобы операция
/// могла продолжиться после сворачивания редактора в фон.
async function saveDexEntries(
  projectName: string,
  apkPath: string,
  pending: PendingDexSave[],
  token: number,
): Promise<number> {
  let saved = 0;

  for (const entry of pending) {
    try {
      await invoke('apk_dex_class_write', {
        projectName,
        path: apkPath,
        dex: entry.dex,
        classPath: entry.classPath,
        content: entry.content,
      });
    } catch (err) {
      throw new Error(`${dexClassSimpleName(entry.classPath)}: ${errorText(err)}`);
    }
    entry.buffer.saved = entry.content;
    if (token === state.dex.token) {
      markDexClassModified(entry.dex, entry.classPath);
    }
    saved++;
  }

  return saved;
}

async function buildDexApk() {
  if (!state.dex.open || !state.dex.apkPath || !state.dex.dex) return;
  if (state.dex.loading || state.dex.building || state.dex.saving) return;

  const token = state.dex.token;
  const projectName = state.currentProject?.name || '';
  const apkName = state.dex.apkName;
  const apkPath = state.dex.apkPath;
  const pending: PendingDexSave[] = unsavedDexBuffers().map((entry) => ({
    dex: entry.dex,
    classPath: entry.classPath,
    content: entry.buffer.content,
    buffer: entry.buffer,
  }));
  const unsaved = pending.length;
  const prompt = unsaved > 0
    ? `Save ${unsaved === 1 ? '1 class edit' : `${unsaved} class edits`} and rebuild ${apkName}?\n\nThe original apk will be replaced.`
    : `Rebuild ${apkName} from the edited smali?\n\nThe original apk will be replaced.`;
  if (!(await uiConfirm(prompt, { title: 'Rebuild apk', confirmLabel: 'Rebuild' }))) return;

  const current = () => token === state.dex.token && state.dex.open;
  const backgrounded = () => dexBackgroundedToken === token;

  state.dex.building = true;
  state.dex.backgroundable = false;
  state.dex.progress = null;
  state.dex.loadingDesc = unsaved > 0 ? 'Saving class edits…' : 'Rebuilding the apk…';
  renderDexLoading();
  renderDexChrome();

  try {
    if (unsaved > 0) {
      await saveDexEntries(projectName, apkPath, pending, token);
      if (!current()) return;
    }

    state.dex.backgroundable = true;
    state.dex.loadingDesc = 'Building dex and resources…';
    renderDexLoading();
    const result = await invoke<any>('apk_build', { projectName, path: apkPath }, {
      restore: () => restoreDexTask(projectName, apkPath),
      restoreLabel: 'Open dex editor',
      restoreWhenDone: true,
      onTask: (id) => {
        if (current()) state.dex.activeTaskId = id;
      },
      onSettled: (ok) => {
        if (backgrounded() && ok) void refreshExplorerSources();
      },
    });
    if (backgrounded() || !current()) return;
    state.dex.activeTaskId = null;

    // После сборки бэкенд заново снимает слепок: правки уже в apk.
    for (const dexName of Array.from(state.dex.modifiedByDex.keys())) {
      state.dex.modifiedByDex.set(dexName, new Set());
    }
    const size = result?.size ?? 0;
    setDexNote(`Rebuilt ${apkName} · ${formatSize(size)}`, 'success');
    void refreshExplorerSources();
  } catch (err) {
    if (backgrounded() || !current()) return;
    state.dex.activeTaskId = null;
    if (isCancelledError(err)) {
      setDexNote('Build cancelled');
    } else {
      console.error('Failed to build apk from dex editor:', err);
      setDexNote(errorText(err), 'error');
    }
  } finally {
    if (current()) {
      state.dex.building = false;
      state.dex.backgroundable = false;
      state.dex.activeTaskId = null;
      renderDexLoading();
      renderDexChrome();
      renderDexTabs();
      renderDexSidebar(true);
    }
  }
}

/// Собирает apk обратно из правленого smali. Сборка идёт во временный
/// файл, и только потом заменяет исходный apk, так что упавший build не
/// оставит после себя битый архив.
async function buildApk() {
  const source = state.explorerSection;
  if (!source || (source.kind !== 'smali' && source.kind !== 'apk')) return;
  if (!(await confirmEditorDiscard())) return;

  const apkPath = source.kind === 'apk' ? source.path : source.apkPath;
  if (!apkPath) return;
  const apkName = apkPath.split(/[\\/]/).pop() || apkPath;
  if (!(await uiConfirm(`Rebuild ${apkName} from the edited smali, resources and XML?\n\nThe original apk will be replaced.`, {
    title: 'Rebuild apk',
    confirmLabel: 'Rebuild',
  }))) {
    return;
  }

  const button = els.explorerBuild as HTMLButtonElement;
  button.disabled = true;
  beginApkProgress();

  try {
    const result = await invoke<any>('apk_build', {
      projectName: state.currentProject?.name,
      path: apkPath,
    });
    await uiAlert(`Rebuilt ${apkName} · ${formatSize(result.size)}`);
  } catch (err) {
    console.error('Failed to build apk:', err);
    alertError(err);
  } finally {
    endApkProgress();
    button.disabled = false;
  }
}

function resourceSourceName(path: string): string {
  return path.split(/[\\/]/).pop() || path;
}

async function loadResourceTable(mode: 'apk' | 'arsc', targetPath: string, tablePath: string) {
  const file = await invoke<any>('read_resource_table', { path: tablePath });
  const content = file.content ?? '';
  const data = JSON.parse(content);
  state.resources = {
    ...emptyResourceState(),
    mode,
    targetPath,
    path: tablePath,
    data,
    saved: content,
  };
  els.resourcesPath!.textContent = tablePath;
  (els.resourcesSearch as HTMLInputElement).value = '';
  showResourcesOverlay();
  renderResources();
}

/// Открывает таблицу ресурсов apk в редакторе. Бинарный `resources.arsc`
/// читать бесполезно, поэтому APKEditor разбирает его в json, а правим мы
/// уже этот json — сборка apk пересоберёт таблицу из него.
async function openApkResources() {
  const apk = state.explorerSection;
  if (!apk || apk.kind !== 'apk') return;
  if (!(await confirmResourcesDiscard())) return;

  beginApkProgress();
  try {
    const table = await invoke<string>('apk_resources_table', {
      projectName: state.currentProject?.name,
      path: apk.path,
    });
    await loadResourceTable('apk', apk.path, table);
  } catch (err) {
    console.error('Failed to open the resource table:', err);
    alertError(err);
  } finally {
    endApkProgress();
  }
}

/// Открывает самостоятельный `.arsc` (из раздела или корня проекта):
/// при первом открытии он распаковывается в JSON во временную рабочую
/// папку `<проект>/.arsc/…`, дальнейшие правки идут в JSON, а Pack
/// собирает его обратно в исходный `.arsc`.
async function openStandaloneArsc(path: string) {
  if (!state.currentProject || !path) return;
  if (!(await confirmResourcesDiscard())) return;

  beginApkProgress();
  try {
    const unpacked = await invoke<any>('arsc_unpack', {
      projectName: state.currentProject.name,
      path,
    });
    await loadResourceTable('arsc', path, unpacked?.table);
  } catch (err) {
    console.error('Failed to unpack resources.arsc:', err);
    alertError(err);
  } finally {
    endApkProgress();
  }
}

/// У APKEditor таблица — JSON с пакетами, типами и вариантами
/// конфигурации. Панель ниже показывает именно эти данные, а не копию,
/// поэтому сохранённый JSON по-прежнему можно собрать обратно.
function resourcePackages(): any[] {
  return Array.isArray(state.resources.data?.packages) ? state.resources.data.packages : [];
}

function resourceTypes(packageIndex: number): Array<{ key: string; name: string; id: number; specIndex: number; typeIndex: number; type: any }> {
  const pkg = resourcePackages()[packageIndex];
  const types: Array<{ key: string; name: string; id: number; specIndex: number; typeIndex: number; type: any }> = [];
  pkg?.specs?.forEach((spec: any, specIndex: number) => spec.types?.forEach((type: any, typeIndex: number) => {
    types.push({ key: `${specIndex}:${typeIndex}`, name: type.name || `type_${type.id}`, id: type.id, specIndex, typeIndex, type });
  }));
  return types;
}

function resourceId(pkg: any, type: any, entry: any): string {
  const id = ((Number(pkg?.package_id) & 0xff) << 24) | ((Number(type?.id) & 0xff) << 16) | (Number(entry?.id) & 0xffff);
  return `0x${(id >>> 0).toString(16).padStart(8, '0')}`;
}

function resourceDirty(): boolean {
  return !!state.resources.path && state.resources.dirty;
}

/// В JSON APKEditor оболочка entry содержит ID и информацию для таблицы.
/// Пользователь меняет payload ресурса и имя; ID записи и структуру
/// spec/type таблица оставляет прежними, если не добавлять/удалять
/// ресурс явными кнопками.
function resourcePayload(entry: any): any {
  if (entry && Object.prototype.hasOwnProperty.call(entry, 'value')) return entry.value;
  if (entry && Object.prototype.hasOwnProperty.call(entry, 'values')) return entry.values;
  return null;
}

function resourcePayloadName(entry: any): string {
  return entry && Object.prototype.hasOwnProperty.call(entry, 'values') ? 'values' : 'value';
}

function selectedResourceEntry(): {
  packageIndex: number;
  specIndex: number;
  typeIndex: number;
  entryIndex: number;
  pkg: any;
  spec: any;
  type: any;
  entry: any;
} | null {
  const selected = state.resources.selected;
  if (!selected) return null;
  const pkg = resourcePackages()[selected.packageIndex];
  const spec = pkg?.specs?.[selected.specIndex];
  const type = spec?.types?.[selected.typeIndex];
  const entry = type?.entries?.[selected.entryIndex];
  if (!pkg || !spec || !type || !entry) return null;
  return {
    ...selected,
    pkg,
    spec,
    type,
    entry,
  };
}

function resourceNamePending(info = selectedResourceEntry()): boolean {
  if (!info) return false;
  const input = els.resourcesEntryName as HTMLInputElement;
  return !input.disabled && input.value !== (info.entry.entry_name || '');
}

function resourceEditorDirty(): boolean {
  if (resourceDirty()) return true;
  const info = selectedResourceEntry();
  if (!info) return false;
  if (resourceNamePending(info)) return true;
  const payload = resourcePayload(info.entry);
  if (payload === null) return false;
  return (els.resourcesValue as HTMLTextAreaElement).value !== JSON.stringify(payload, null, 2);
}

function setResourceNote(text: string, error = false) {
  state.resources.note = text;
  state.resources.noteError = error;
  if (els.resourcesNote) {
    els.resourcesNote.textContent = text;
    els.resourcesNote.classList.toggle('error', error);
  }
}

async function confirmResourcesDiscard(): Promise<boolean> {
  if (!resourceEditorDirty()) return true;
  if (!(await uiConfirm('resources.arsc has unsaved changes.\n\nDiscard them?', {
    title: 'Unsaved changes',
    confirmLabel: 'Discard',
    danger: true,
  }))) return false;
  if (state.resources.saved) {
    try {
      state.resources.data = JSON.parse(state.resources.saved);
    } catch {
      // saved всегда валидный JSON, иначе таблицу не открыли бы
    }
  }
  state.resources.dirty = false;
  setResourceNote('Discarded unsaved changes');
  return true;
}

function validateResourcePayload(payloadName: string, payload: any): string | null {
  if (payloadName === 'value') {
    if (!payload || Array.isArray(payload) || typeof payload !== 'object') {
      return 'A simple resource value must be a JSON object.';
    }
    if (typeof payload.value_type !== 'string' || !payload.value_type) {
      return 'A simple resource value needs a value_type string.';
    }
    if (!Object.prototype.hasOwnProperty.call(payload, 'data')) {
      return 'A simple resource value needs a data field.';
    }
    return null;
  }
  if (!Array.isArray(payload)) {
    return 'A complex resource value must be a JSON array.';
  }
  for (const item of payload) {
    if (!item || Array.isArray(item) || typeof item !== 'object') {
      return 'Every complex value item must be a JSON object.';
    }
    if (typeof item.value_type !== 'string' || !item.value_type) {
      return 'Every complex value item needs a value_type string.';
    }
    if (!Object.prototype.hasOwnProperty.call(item, 'data')) {
      return 'Every complex value item needs a data field.';
    }
  }
  return null;
}

/// Переносит правку JSON из textarea в state.data, не записывая файл.
/// Нужен перед Save, сборкой и структурными правками, чтобы не потерять
/// набранное значение.
function commitResourceDraft(): boolean {
  const info = selectedResourceEntry();
  if (!info) return true;
  const payload = resourcePayload(info.entry);
  if (payload === null) return true;
  const payloadName = resourcePayloadName(info.entry);
  const area = els.resourcesValue as HTMLTextAreaElement;
  const original = JSON.stringify(payload, null, 2);
  if (area.value === original) return true;

  let next: any;
  try {
    next = JSON.parse(area.value);
  } catch (err) {
    setResourceNote(`Invalid value JSON: ${errorText(err)}`, true);
    return false;
  }
  const error = validateResourcePayload(payloadName, next);
  if (error) {
    setResourceNote(error, true);
    return false;
  }
  // Не заменяем entry целиком: `id`, `entry_name` и флаги таблицы должны
  // остаться такими, какими APKEditor их прочитал.
  info.entry[payloadName] = next;
  state.resources.dirty = true;
  return true;
}

function renderResourcesCrumbs() {
  const parts: Array<{ name: string; click?: () => void }> = [{ name: 'resources', click: () => void openResourceRoot() }];
  const pkg = state.resources.packageIndex === null ? null : resourcePackages()[state.resources.packageIndex];
  if (pkg) parts.push({ name: pkg.package_name || `package_${pkg.package_id}`, click: () => void openResourcePackage(state.resources.packageIndex!) });
  const type = state.resources.typeKey && state.resources.packageIndex !== null
    ? resourceTypes(state.resources.packageIndex).find((item) => item.key === state.resources.typeKey) : null;
  if (type) parts.push({ name: type.name });

  els.resourcesCrumbs!.innerHTML = parts.map((part, index) => {
    const current = index === parts.length - 1;
    return `${index ? '<span class="crumb-sep">/</span>' : ''}<button class="crumb${current ? ' crumb-current' : ''}" data-crumb="${index}" ${current ? 'disabled' : ''}>${escapeHtml(part.name)}</button>`;
  }).join('');
  els.resourcesCrumbs!.querySelectorAll('[data-crumb]').forEach((button) => {
    const part = parts[Number((button as HTMLElement).dataset.crumb)];
    if (part?.click) button.addEventListener('click', part.click);
  });
}

function renderResourceChrome() {
  const dirty = resourceEditorDirty();
  const building = state.resources.building;
  els.resourcesState!.textContent = building ? 'Building…' : dirty ? 'Modified' : 'Saved';
  (els.resourcesSave as HTMLButtonElement).disabled = building || !dirty || !state.resources.path;
  (els.resourcesBuild as HTMLButtonElement).disabled = building || !state.resources.path;
  (els.resourcesReset as HTMLButtonElement).disabled = building;
  (els.resourcesClose as HTMLButtonElement).disabled = building;
  els.resourcesBackground?.classList.toggle('hidden', !building);
  els.resourcesBuild!.textContent = state.resources.mode === 'arsc' ? 'Pack .arsc' : 'Build apk';
  els.resourcesNote!.textContent = state.resources.note;
  els.resourcesNote!.classList.toggle('error', state.resources.noteError);

  const progress = state.resources.progress;
  const showProgress = building && progress !== null;
  els.resourcesProgress?.classList.toggle('hidden', !showProgress);
  if (els.resourcesProgressBar) {
    const value = showProgress
      ? Math.max(0, Math.min(100, progress as number))
      : 0;
    els.resourcesProgressBar.style.width = `${value}%`;
  }
  els.resourcesProgress?.setAttribute(
    'aria-valuenow',
    showProgress ? String(Math.round(progress as number)) : '0',
  );
}

function renderResources(animate?: ListEnterDirection) {
  const list = els.resourcesList!;
  const needle = state.resources.filter.trim().toLowerCase();
  const packageIndex = state.resources.packageIndex;
  const type = packageIndex === null || !state.resources.typeKey
    ? null : resourceTypes(packageIndex).find((item) => item.key === state.resources.typeKey) || null;
  renderResourcesCrumbs();

  if (packageIndex === null) {
    const packages = resourcePackages().map((pkg, index) => ({ pkg, index })).filter(({ pkg }) => !needle || String(pkg.package_name).toLowerCase().includes(needle));
    list.innerHTML = packages.map(({ pkg, index }) => `<button class="resources-row" data-package="${index}" type="button"><span class="explorer-row-icon">${ICON_FOLDER}</span><span class="explorer-row-name">${escapeHtml(pkg.package_name || `package_${pkg.package_id}`)}</span><span class="explorer-row-size">0x${Number(pkg.package_id).toString(16)}</span></button>`).join('') || '<div class="explorer-empty">No resource packages found</div>';
    list.querySelectorAll('[data-package]').forEach((row) => row.addEventListener('click', () => void openResourcePackage(Number((row as HTMLElement).dataset.package))));
  } else if (!type) {
    const types = resourceTypes(packageIndex).filter((item) => !needle || item.name.toLowerCase().includes(needle));
    list.innerHTML = types.map((item) => `<button class="resources-row" data-type="${item.key}" type="button"><span class="explorer-row-icon">${ICON_FOLDER}</span><span class="explorer-row-name">${escapeHtml(item.name)}</span><span class="explorer-row-size">type ${item.id}</span></button>`).join('') || '<div class="explorer-empty">No resource types found</div>';
    list.querySelectorAll('[data-type]').forEach((row) => row.addEventListener('click', () => void openResourceType((row as HTMLElement).dataset.type!)));
  } else {
    const pkg = resourcePackages()[packageIndex];
    const entries = (type.type.entries || []).map((entry: any, entryIndex: number) => ({ entry, entryIndex }))
      .filter(({ entry }: any) => !needle || `${entry.entry_name} ${resourceId(pkg, type.type, entry)}`.toLowerCase().includes(needle));
    list.innerHTML = entries.map(({ entry, entryIndex }: any) => {
      const selected = state.resources.selected?.entryIndex === entryIndex && state.resources.selected?.typeIndex === type.typeIndex && state.resources.selected?.specIndex === type.specIndex;
      return `<button class="resources-row${selected ? ' selected' : ''}" data-entry="${entryIndex}" type="button"><span class="explorer-row-icon">${ICON_RESOURCE}</span><span class="explorer-row-name">${escapeHtml(entry.entry_name || `entry_${entry.id}`)}</span><span class="explorer-row-size">${resourceId(pkg, type.type, entry)}</span></button>`;
    }).join('') || '<div class="explorer-empty">No entries match this filter</div>';
    list.querySelectorAll('[data-entry]').forEach((row) => row.addEventListener('click', () => void selectResourceEntry({ packageIndex, specIndex: type.specIndex, typeIndex: type.typeIndex, entryIndex: Number((row as HTMLElement).dataset.entry) })));
  }
  if (animate) animateListEnter(list, animate);
  renderResourceDetail();
}

function renderResourceDetail() {
  const selected = state.resources.selected;
  const detail = els.resourcesValue as HTMLTextAreaElement;
  const nameInput = els.resourcesEntryName as HTMLInputElement;
  const addButton = els.resourcesAdd as HTMLButtonElement;
  const deleteButton = els.resourcesDelete as HTMLButtonElement;
  const typeDesc = state.resources.packageIndex !== null && state.resources.typeKey
    ? resourceTypes(state.resources.packageIndex).find((item) => item.key === state.resources.typeKey) || null
    : null;
  addButton.disabled = !typeDesc;

  if (!selected) {
    els.resourcesDetailTitle!.textContent = 'Select a resource';
    els.resourcesDetailMeta!.textContent = typeDesc
      ? `Use Add entry to create a resource in ${typeDesc.name}.`
      : 'Choose an entry to inspect or edit its value.';
    detail.value = '';
    detail.disabled = true;
    nameInput.value = '';
    nameInput.disabled = true;
    deleteButton.disabled = true;
    renderResourceChrome();
    return;
  }

  const pkg = resourcePackages()[selected.packageIndex];
  const type = pkg.specs[selected.specIndex].types[selected.typeIndex];
  const entry = type.entries[selected.entryIndex];
  els.resourcesDetailTitle!.textContent = `${type.name}/${entry.entry_name || `entry_${entry.id}`}`;
  const payload = resourcePayload(entry);
  const payloadName = resourcePayloadName(entry);
  els.resourcesDetailMeta!.textContent = payload === null
    ? `${resourceId(pkg, type, entry)}  no editable value`
    : `${resourceId(pkg, type, entry)}  editing ${payloadName}; Save table stores the JSON`;
  detail.value = payload === null ? '' : JSON.stringify(payload, null, 2);
  detail.disabled = payload === null;
  nameInput.value = entry.entry_name || '';
  nameInput.disabled = false;
  deleteButton.disabled = false;
  renderResourceChrome();
}

function resourceLevel(): number {
  if (state.resources.packageIndex === null) return 0;
  return state.resources.typeKey ? 2 : 1;
}

async function openResourceRoot() {
  if (!(await confirmResourcesDiscard())) return;
  const before = resourceLevel();
  state.resources.packageIndex = null;
  state.resources.typeKey = null;
  state.resources.selected = null;
  renderResources(before > 0 ? 'back' : 'fade');
}

async function openResourcePackage(index: number) {
  if (!(await confirmResourcesDiscard())) return;
  const before = resourceLevel();
  state.resources.packageIndex = index;
  state.resources.typeKey = null;
  state.resources.selected = null;
  renderResources(before < 1 ? 'forward' : before > 1 ? 'back' : 'fade');
}

async function openResourceType(key: string) {
  if (!(await confirmResourcesDiscard())) return;
  const before = resourceLevel();
  state.resources.typeKey = key;
  state.resources.selected = null;
  renderResources(before < 2 ? 'forward' : 'fade');
}

async function selectResourceEntry(location: ResourceLocation) {
  if (!(await confirmResourcesDiscard())) return;
  state.resources.selected = location;
  renderResources();
}

function showResourcesOverlay() {
  els.resourcesOverlay!.classList.add('active');
}

async function closeResources() {
  if (state.resources.building) return;
  if (!(await confirmResourcesDiscard())) return;
  state.resources = emptyResourceState();
  els.resourcesOverlay!.classList.remove('active');
}

/// Значение по умолчанию для нового значения ресурса: повторяем тип
/// существующих записей этого типа, чтобы таблица осталась корректной.
function defaultValueData(valueType: string): any {
  switch (valueType) {
    case 'STRING':
      return '';
    case 'BOOLEAN':
      return false;
    case 'NULL':
      return 1;
    default:
      return 0;
  }
}

function defaultResourceEntryPayload(type: any): any {
  const entries = Array.isArray(type.entries) ? type.entries : [];
  const sample = entries.find((item: any) => item && item.value)
    || entries.find((item: any) => item && item.values);
  if (sample && Object.prototype.hasOwnProperty.call(sample, 'values')) {
    return { is_complex: true, values: [] };
  }
  let valueType = 'STRING';
  if (sample?.value?.value_type) {
    valueType = String(sample.value.value_type);
  } else if (type.name === 'bool') {
    valueType = 'BOOLEAN';
  } else if (type.name === 'integer') {
    valueType = 'DEC';
  } else if (type.name === 'dimen') {
    valueType = 'DIMENSION';
  } else if (type.name === 'color') {
    valueType = 'COLOR_ARGB8';
  } else if (type.name === 'fraction') {
    valueType = 'FRACTION';
  }
  return { value: { value_type: valueType, data: defaultValueData(valueType) } };
}

function addResourceEntry() {
  const packageIndex = state.resources.packageIndex;
  const typeKey = state.resources.typeKey;
  if (packageIndex === null || !typeKey) return;
  const typeDesc = resourceTypes(packageIndex).find((item) => item.key === typeKey);
  if (!typeDesc) return;
  if (!commitResourceDraft()) return;

  const pkg = resourcePackages()[packageIndex];
  const spec = pkg.specs[typeDesc.specIndex];
  const type = typeDesc.type;
  let maxId = -1;
  for (const variant of spec.types || []) {
    for (const entry of variant.entries || []) {
      maxId = Math.max(maxId, Number(entry.id) || 0);
    }
  }
  for (const flag of spec.spec?.spec_flags || []) {
    maxId = Math.max(maxId, Number(flag.id) || 0);
  }
  if (maxId >= 0xffff) {
    setResourceNote('This resource type has no free entry IDs left.', true);
    return;
  }

  const id = maxId + 1;
  const names = new Set<string>();
  for (const variant of spec.types || []) {
    for (const entry of variant.entries || []) {
      if (entry.entry_name) names.add(String(entry.entry_name));
    }
  }
  const base = `new_${String(type.name || 'entry').replace(/[^A-Za-z0-9_]/g, '_')}_${id}`;
  let name = base;
  let suffix = 1;
  while (names.has(name)) name = `${base}_${++suffix}`;

  if (!Array.isArray(type.entries)) type.entries = [];
  const entry = { id, entry_name: name, ...defaultResourceEntryPayload(type) };
  type.entries.push(entry);
  state.resources.dirty = true;
  state.resources.selected = {
    packageIndex,
    specIndex: typeDesc.specIndex,
    typeIndex: typeDesc.typeIndex,
    entryIndex: type.entries.length - 1,
  };
  setResourceNote(`Added ${type.name}/${name} (${resourceId(pkg, type, entry)}) — not saved yet`);
  renderResources();
  const nameInput = els.resourcesEntryName as HTMLInputElement;
  nameInput.focus();
  nameInput.select();
}

/// Переносит изменённое имя из поля в entry. Имя относится к ресурсу
/// целиком: одинаковый entry ID во всех конфигурациях должен носить одно
/// имя, иначе сборка таблицы развалится. Возвращает число обновлённых
/// записей.
function commitResourceName(info = selectedResourceEntry()): { ok: boolean; renamed: number } {
  if (!info) return { ok: true, renamed: 0 };
  const input = els.resourcesEntryName as HTMLInputElement;
  if (input.disabled) return { ok: true, renamed: 0 };
  const original = info.entry.entry_name || '';
  if (input.value === original) return { ok: true, renamed: 0 };

  const oldName = original || `entry_${info.entry.id}`;
  const next = input.value.trim();
  if (!next) {
    input.value = original;
    setResourceNote('Entry name cannot be empty.', true);
    return { ok: false, renamed: 0 };
  }
  if (next === oldName) {
    input.value = original;
    return { ok: true, renamed: 0 };
  }

  const id = Number(info.entry.id);
  const spec = info.pkg.specs[info.specIndex];
  for (const variant of spec.types || []) {
    for (const entry of variant.entries || []) {
      if (Number(entry.id) !== id && String(entry.entry_name || '') === next) {
        input.value = original;
        setResourceNote(`Another entry in ${info.type.name} already uses "${next}".`, true);
        return { ok: false, renamed: 0 };
      }
    }
  }

  let renamed = 0;
  for (const variant of spec.types || []) {
    for (const entry of variant.entries || []) {
      if (Number(entry.id) === id) {
        entry.entry_name = next;
        renamed++;
      }
    }
  }
  if (renamed > 0) state.resources.dirty = true;
  input.value = next;
  return { ok: true, renamed };
}

function renameSelectedResource() {
  const info = selectedResourceEntry();
  if (!info) return;
  const input = els.resourcesEntryName as HTMLInputElement;
  if (input.value.trim() === (info.entry.entry_name || `entry_${info.entry.id}`)) {
    input.value = info.entry.entry_name || '';
    renderResourceChrome();
    return;
  }
  if (!commitResourceDraft()) {
    input.value = info.entry.entry_name || '';
    renderResourceChrome();
    return;
  }
  const result = commitResourceName(info);
  if (!result.ok) {
    renderResourceChrome();
    return;
  }
  if (result.renamed === 0) {
    renderResourceChrome();
    return;
  }
  const next = info.entry.entry_name;
  setResourceNote(`Renamed ${result.renamed} ${result.renamed === 1 ? 'entry' : 'entries'} to ${next} — not saved yet`);
  renderResources();
}

/// Удаляет ресурс из всех конфигураций типа и убирает его флаг из spec:
/// оставленный ID в spec_flags сломал бы сборку таблицы.
async function deleteSelectedResource() {
  const info = selectedResourceEntry();
  if (!info) return;
  const name = info.entry.entry_name || `entry_${info.entry.id}`;
  const id = Number(info.entry.id);
  const resId = resourceId(info.pkg, info.type, info.entry);
  if (!(await uiConfirm(`Delete resource "${name}" (${resId}) from every configuration?`, {
    title: 'Delete resource',
    confirmLabel: 'Delete',
    danger: true,
  }))) return;

  const spec = info.pkg.specs[info.specIndex];
  let removed = 0;
  for (const variant of spec.types || []) {
    if (!Array.isArray(variant.entries)) continue;
    const before = variant.entries.length;
    variant.entries = variant.entries.filter((entry: any) => Number(entry.id) !== id);
    removed += before - variant.entries.length;
  }
  if (spec.spec && Array.isArray(spec.spec.spec_flags)) {
    spec.spec.spec_flags = spec.spec.spec_flags.filter((flag: any) => Number(flag.id) !== id);
  }
  state.resources.dirty = true;
  state.resources.selected = null;
  setResourceNote(`Deleted ${name} from ${removed} ${removed === 1 ? 'configuration' : 'configurations'} — not saved yet`);
  renderResources();
}

/// Перечитывает таблицу ресурсов из исходного apk или `.arsc`, сбрасывая
/// правки только в таблице и не задевая остальные изменения.
async function resetResources() {
  const mode = state.resources.mode;
  const targetPath = state.resources.targetPath;
  if (!state.resources.path || !targetPath || state.resources.building) return;
  if (!(await confirmResourcesDiscard())) return;

  beginApkProgress();
  try {
    const command = mode === 'arsc' ? 'arsc_reset_table' : 'apk_reset_resources_table';
    const table = await invoke<string>(command, {
      projectName: state.currentProject?.name,
      path: targetPath,
    });
    const file = await invoke<any>('read_resource_table', { path: table });
    const content = file.content ?? '';
    const data = JSON.parse(content);
    state.resources = {
      ...emptyResourceState(),
      mode,
      targetPath,
      path: table,
      data,
      saved: content,
      note: mode === 'arsc'
        ? 'Restored table from the original .arsc'
        : 'Restored table from the original apk',
    };
    els.resourcesPath!.textContent = table;
    (els.resourcesSearch as HTMLInputElement).value = '';
    renderResources();
  } catch (err) {
    console.error('Failed to reset the resource table:', err);
    setResourceNote(errorText(err), true);
  } finally {
    endApkProgress();
  }
}

/// Записывает JSON таблицы на диск. Возвращает false, если правка в
/// textarea некорректна или файл не записался.
async function writeResourcesTable(showNote = true): Promise<boolean> {
  if (!state.resources.path || state.resources.building) return false;
  if (!commitResourceDraft()) return false;
  if (!commitResourceName().ok) return false;

  const content = JSON.stringify(state.resources.data);
  try {
    await invoke('write_resource_table', { path: state.resources.path, content });
    state.resources.saved = content;
    state.resources.dirty = false;
    if (showNote) setResourceNote('Saved table to disk');
    renderResources();
    return true;
  } catch (err) {
    setResourceNote(errorText(err), true);
    return false;
  }
}

async function saveResources() {
  await writeResourcesTable(true);
}

/// Собирает таблицу обратно: для apk — пересобирает apk, для
/// самостоятельного `.arsc` — упаковывает бинарную таблицу и заменяет
/// исходный файл.
async function buildResources() {
  if (!state.resources.path || !state.resources.targetPath || state.resources.building) return;
  if (!commitResourceDraft()) return;
  if (!commitResourceName().ok) return;

  const resources = state.resources;
  const projectName = state.currentProject?.name || '';
  const mode = resources.mode;
  const targetPath = resources.targetPath;
  const tablePath = resources.path;
  const name = resourceSourceName(targetPath);
  const prompt = mode === 'arsc'
    ? `Pack ${name} from the edited resource table?\n\nThe original .arsc will be replaced.`
    : `Rebuild ${name} from the edited resource table?\n\nThe original apk will be replaced.`;
  if (!(await uiConfirm(prompt, { title: 'Rebuild apk', confirmLabel: 'Rebuild' }))) return;
  if (resourceDirty() && !(await writeResourcesTable(false))) return;
  if (state.resources !== resources) return;

  resources.building = true;
  resources.progress = null;
  resources.note = 'Starting build…';
  resources.noteError = false;
  renderResourceChrome();
  const isCurrent = () => state.resources === resources;
  try {
    const command = mode === 'arsc' ? 'arsc_pack' : 'apk_build';
    const result = await invoke<any>(command, { projectName, path: targetPath }, {
      restore: () => {
        void restoreResourcesTask(projectName, mode, targetPath, tablePath);
      },
      restoreLabel: mode === 'arsc' ? 'Open table' : 'Open resources',
      restoreWhenDone: true,
      onTask: (id) => {
        resources.activeTaskId = id;
      },
      onSettled: (ok) => {
        if (!isCurrent() && ok) void refreshExplorerSources();
      },
    });
    if (!isCurrent()) return;
    resources.activeTaskId = null;
    const size = formatSize(result?.size ?? 0);
    setResourceNote(mode === 'arsc' ? `Packed ${name} · ${size}` : `Built ${name} · ${size}`);
    void refreshExplorerSources();
    renderResources();
  } catch (err) {
    if (!isCurrent()) return;
    resources.activeTaskId = null;
    if (isCancelledError(err)) {
      setResourceNote('Build cancelled');
    } else {
      console.error('Failed to pack the resource table:', err);
      setResourceNote(errorText(err), true);
    }
  } finally {
    if (isCurrent()) {
      resources.building = false;
      resources.progress = null;
      resources.activeTaskId = null;
      renderResourceChrome();
    }
  }
}

/// Сворачивает сборку таблицы ресурсов в док задач: состояние редактора
/// сбрасывается, а локальный сценарий сам доигрывает запрос и обновит
/// проводник по завершении.
function backgroundResourcesBuild() {
  const resources = state.resources;
  if (!resources.building || !resources.path) return;
  state.resources = emptyResourceState();
  els.resourcesOverlay?.classList.remove('active');
  revealTaskDock();
}

async function restoreResourcesTask(
  projectName: string,
  mode: 'apk' | 'arsc',
  targetPath: string,
  tablePath: string,
) {
  if (!state.currentProject || state.currentProject.name !== projectName) {
    void uiAlert(`Open the project “${projectName}” to return to this task.`);
    return;
  }
  if (state.resources.building) return;
  if (els.resourcesOverlay?.classList.contains('active') && state.resources.path === tablePath) return;
  if (!(await confirmResourcesDiscard())) return;

  try {
    await loadResourceTable(mode, targetPath, tablePath);
  } catch (err) {
    try {
      const table = mode === 'arsc'
        ? (await invoke<any>('arsc_unpack', { projectName, path: targetPath }))?.table
        : await invoke<string>('apk_resources_table', { projectName, path: targetPath });
      if (!table) throw err;
      await loadResourceTable(mode, targetPath, table);
    } catch (fallbackErr) {
      console.error('Failed to reopen the resource table:', fallbackErr);
      alertError(fallbackErr);
    }
  }
}

/// Запоминает jar, выбранный пользователем: переменную окружения у него
/// обычно не настроено.
async function chooseApkTool() {
  try {
    const selected = await openDialog({
      multiple: false,
      filters: [{ name: 'APKEditor', extensions: ['jar'] }],
    });

    const file = Array.isArray(selected) ? selected[0] : selected;
    if (!file) return;

    await invoke('apk_set_tool', { path: file });
    await refreshApkTool();
    renderApkToolNote();
  } catch (err) {
    console.error('Failed to set APKEditor path:', err);
    alertError(err);
  }
}

// ─── Поиск по файлу ───────────────────────────────────────────────────
/// Ctrl+F поднимает панель поиска над текстом, Enter и Shift+Enter
/// перебирают совпадения, Esc закрывает. Регистр не учитывается:
/// в `build.prop` ключи пишут как попало, и разница в регистре почти
/// никогда не нужна, а ложных совпадений меньше.

function openFind() {
  if (!state.editor.path) return;

  const area = els.editorArea as HTMLTextAreaElement;
  const input = els.findInput as HTMLInputElement;

  // Выделенное — самый вероятный запрос: искать стоит сразу с тем, что
  // пользователь уже отметил.
  const selected = area.value.slice(area.selectionStart, area.selectionEnd);
  if (selected && !selected.includes('\n')) input.value = selected;

  state.find.open = true;
  els.editorFind!.classList.remove('hidden');
  input.focus();
  input.select();
  updateFind();
}

function closeFind() {
  if (!state.find.open) return;

  state.find.open = false;
  state.find.query = '';
  state.find.matches = [];
  state.find.current = -1;
  els.editorFind!.classList.add('hidden');
  (els.editorArea as HTMLTextAreaElement).focus();
  renderCodeLayer();
}

/// Пересчитывает совпадения и переходит к первому. `anchor` — смещение,
/// на котором стояли совпадения до правки текста: после ввода имеет
/// смысл остаться на том же месте, а не прыгать в начало файла.
function updateFind(anchor = -1) {
  const query = (els.findInput as HTMLInputElement).value;
  state.find.query = query;
  const text = (els.editorArea as HTMLTextAreaElement).value;
  state.find.matches = query ? findMatches(text, query) : [];
  state.find.current = state.find.matches.length ? 0 : -1;

  if (anchor >= 0) {
    const nearest = state.find.matches.findIndex((at) => at >= anchor);
    state.find.current = nearest >= 0 ? nearest : 0;
  }

  renderFindCount();
  renderCodeLayer();
  revealCurrentMatch();
}

function renderFindCount() {
  const total = state.find.matches.length;
  const label = els.findCount!;

  if (total === 0) {
    label.textContent = state.find.query ? 'No results' : '0 / 0';
    label.classList.add('none');
    return;
  }

  label.classList.remove('none');
  label.textContent = `${state.find.current + 1} / ${total}`;
}

function gotoMatch(step: number) {
  const total = state.find.matches.length;
  if (total === 0) return;

  // По кругу: искать «следующее» после последнего совпадения имеет
  // смысл только с возвратом в начало.
  state.find.current = (state.find.current + step + total) % total;
  renderFindCount();
  renderCodeLayer();
  revealCurrentMatch();
}

/// Показывает текущее совпадение: выделяет его в textarea и подводит
/// под неё строку. Позиция строки берётся из колонки номеров, где та же
/// строка уже стоит на своём месте.
function revealCurrentMatch() {
  if (state.find.current < 0) return;

  const area = els.editorArea as HTMLTextAreaElement;
  const start = state.find.matches[state.find.current];
  const end = start + state.find.query.length;
  area.setSelectionRange(start, end);
  updateEditorCaret();

  const line = 1 + (area.value.slice(0, start).match(/\n/g)?.length ?? 0);
  const row = els.editorGutterNumbers!.children[line - 1] as HTMLElement | undefined;
  if (!row) return;

  area.scrollTop = Math.max(0, row.offsetTop - area.clientHeight / 3);
  syncHighlightScroll();
}

/// Смещения начал совпадений, без перекрытий: в `ааа` запрос `аа` —
/// одно совпадение, а не два.
function findMatches(text: string, query: string): number[] {
  const haystack = text.toLowerCase();
  const needle = query.toLowerCase();
  const out: number[] = [];

  for (let at = haystack.indexOf(needle); at >= 0; at = haystack.indexOf(needle, at + needle.length)) {
    out.push(at);
  }

  return out;
}

/// Перерисовка подсветки на каждое нажатие клавиши не нужна: за кадр
/// достаточно одного прохода, а нажатий в секунду бывает десяток.
let codeFrame = 0;
function scheduleCodeLayer() {
  if (codeFrame) return;
  codeFrame = requestAnimationFrame(() => {
    codeFrame = 0;
    renderCodeLayer();
  });
}

async function saveEditor() {
  if (!state.editor.readable || !editorDirty()) return;

  const path = state.editor.path;
  const content = (els.editorArea as HTMLTextAreaElement).value;
  const button = els.editorSave as HTMLButtonElement;

  button.disabled = true;
  state.editor.note = 'Saving…';
  state.editor.noteError = false;
  renderEditor();

  try {
    await invoke('write_text_file', { path, content });
    if (state.editor.path !== path) return;
    state.editor.saved = content;
    state.editor.note = state.editor.xml ? 'Saved — Build apk applies XML edits' : '';
  } catch (err) {
    if (state.editor.path !== path) return;
    state.editor.note = errorText(err);
    state.editor.noteError = true;
  }

  renderEditor();
}

/// Сбрасывает только текущую XML-запись к состоянию из apk, не трогая
/// остальные XML-правки в рабочей папке.
async function resetEditorXml() {
  const meta = state.editor.xml;
  if (!meta || !state.editor.readable || !state.currentProject) return;
  if (!(await uiConfirm(`Reset ${state.editor.name} from the apk?\n\nSaved edits to this XML entry will be discarded.`, {
    title: 'Reset XML',
    confirmLabel: 'Reset',
    danger: true,
  }))) return;

  beginApkProgress();
  try {
    const reset = await invoke<any>('apk_xml_reset', {
      projectName: state.currentProject.name,
      path: meta.apkPath,
      entry: meta.entry,
    });
    const file = await invoke<any>('read_text_file', { path: reset.path });
    if (state.editor.xml !== meta) return;
    const content = file.content ?? '';
    state.editor.saved = content;
    state.editor.readable = true;
    state.editor.note = 'Restored from the apk';
    state.editor.noteError = false;
    (els.editorArea as HTMLTextAreaElement).value = content;
    renderCodeLayer();
    renderEditor();
  } catch (err) {
    if (state.editor.xml !== meta) return;
    if (isCancelledError(err)) {
      state.editor.note = 'Reset cancelled';
      state.editor.noteError = false;
    } else {
      state.editor.note = errorText(err);
      state.editor.noteError = true;
    }
    renderEditor();
  } finally {
    endApkProgress();
  }
}

function revertEditor() {
  if (!state.editor.readable) return;
  (els.editorArea as HTMLTextAreaElement).value = state.editor.saved;
  state.editor.note = state.editor.xml ? 'Reverted to saved XML' : '';
  state.editor.noteError = false;
  renderCodeLayer();
  renderEditor();
}

// ─── SELinux Checker ─────────────────────────────────────────────────
function selinuxBusy(): boolean {
  const s = state.selinux;
  return s.checking || s.planning || s.applying;
}

function selinuxIssues(report: any): any[] {
  return report && Array.isArray(report.issues) ? report.issues : [];
}

function selinuxHasFixable(): boolean {
  return selinuxIssues(state.selinux.report).some((issue) => !!issue.fixable);
}

function selinuxStatusInfo(): { text: string; tone: string } {
  const s = state.selinux;
  if (s.checking) {
    return {
      text: s.progressStage ? `${s.progressStage}…` : 'Checking…',
      tone: 'busy',
    };
  }
  if (s.planning) return { text: 'Preparing fixes…', tone: 'busy' };
  if (s.applying) return { text: 'Applying fixes…', tone: 'busy' };
  if (s.report) {
    const issues = selinuxIssues(s.report);
    const errors = issues.filter((i) => i.severity === 'error').length;
    const warnings = issues.filter((i) => i.severity === 'warning').length;
    if (errors === 0) {
      return { text: 'No SELinux errors found', tone: warnings > 0 ? 'warn' : 'ok' };
    }
    return { text: `Errors found: ${errors}, warnings: ${warnings}`, tone: 'error' };
  }
  if (s.message) {
    return { text: s.message, tone: s.messageError ? 'error' : 'info' };
  }
  return { text: 'Select partitions and run a check.', tone: 'info' };
}

function renderSelinuxProgress() {
  const s = state.selinux;
  const percent = Math.max(0, Math.min(100, s.progress));
  els.selinuxProgress?.classList.toggle('hidden', !s.checking);
  els.selinuxProgress?.setAttribute('aria-valuenow', String(Math.round(percent)));
  if (els.selinuxProgressBar) (els.selinuxProgressBar as HTMLElement).style.width = `${percent}%`;
  if (els.selinuxProgressLabel) {
    els.selinuxProgressLabel.textContent = s.checking
      ? (s.progressStage ? `${s.progressStage} · ${Math.round(percent)}%` : `${Math.round(percent)}%`)
      : '';
  }
}

function renderSelinuxStatus() {
  const info = selinuxStatusInfo();
  if (els.selinuxStatus) {
    els.selinuxStatus.textContent = info.text;
    els.selinuxStatus.className = `selinux-status ${info.tone}`;
  }
  if (els.selinuxResultMeta) {
    const report = state.selinux.report;
    if (!report || state.selinux.checking) {
      els.selinuxResultMeta.textContent = '';
    } else {
      const issues = selinuxIssues(report);
      const errors = issues.filter((i) => i.severity === 'error').length;
      const warnings = issues.filter((i) => i.severity === 'warning').length;
      const fixable = issues.filter((i) => i.fixable).length;
      const bits: string[] = [];
      if (errors === 0 && warnings > 0) bits.push(`Warnings: ${warnings}`);
      bits.push(`Fixable: ${fixable}`);
      if (report.layout) bits.push(`Layout: ${report.layout}`);
      if (typeof report.policy_version === 'number') bits.push(`Policy version: ${report.policy_version}`);
      els.selinuxResultMeta.textContent = bits.join(' · ');
    }
  }
}

function renderSelinuxNotes() {
  const notesEl = els.selinuxNotes;
  if (!notesEl) return;
  const notes: string[] = Array.isArray(state.selinux.report?.notes)
    ? state.selinux.report.notes.filter((n: any) => typeof n === 'string' && n.length > 0)
    : [];
  if (!notes.length) {
    notesEl.classList.add('hidden');
    notesEl.innerHTML = '';
    return;
  }
  notesEl.classList.remove('hidden');
  notesEl.innerHTML = notes.map((note) => `<div>${escapeHtml(note)}</div>`).join('');
}

function renderSelinuxTable() {
  const wrap = els.selinuxTableWrap;
  const body = els.selinuxTableBody;
  if (!wrap || !body) return;
  const issues = selinuxIssues(state.selinux.report);
  if (!state.selinux.report || !issues.length) {
    wrap.classList.add('hidden');
    body.innerHTML = '';
    return;
  }
  wrap.classList.remove('hidden');
  body.innerHTML = '';
  for (const issue of issues) {
    const tr = document.createElement('tr');
    tr.className = issue.severity === 'error'
      ? 'selinux-row-error'
      : issue.severity === 'warning'
        ? 'selinux-row-warning'
        : '';

    const codeTd = document.createElement('td');
    codeTd.className = 'selinux-cell-code';
    codeTd.textContent = issue.code || '';

    const locTd = document.createElement('td');
    locTd.className = 'selinux-cell-loc';
    const rel = issue.rel_path || issue.path || '—';
    locTd.textContent = issue.line ? `${rel}:${issue.line}` : rel;

    const msgTd = document.createElement('td');
    msgTd.className = 'selinux-cell-msg';
    msgTd.textContent = issue.message || '';
    if (issue.hint) {
      const hint = document.createElement('div');
      hint.className = 'selinux-hint';
      hint.textContent = issue.hint;
      msgTd.appendChild(hint);
    }

    const fixTd = document.createElement('td');
    fixTd.className = 'selinux-cell-fix';
    const fixSpan = document.createElement('span');
    fixSpan.className = issue.fixable ? 'selinux-fixable-yes' : 'selinux-fixable-no';
    fixSpan.textContent = issue.fixable ? 'Yes' : 'No';
    fixTd.appendChild(fixSpan);

    tr.append(codeTd, locTd, msgTd, fixTd);
    body.appendChild(tr);
  }
}

function renderSelinuxLog() {
  const log = typeof state.selinux.report?.log === 'string' ? state.selinux.report.log : '';
  if (els.selinuxLog) els.selinuxLog.textContent = log;
  els.selinuxLogDetails?.classList.toggle('hidden', !log);
}

function renderSelinuxPartitions() {
  const box = els.selinuxPartitions;
  const empty = els.selinuxPartitionsEmpty;
  if (!box || !empty) return;
  const s = state.selinux;
  box.innerHTML = '';
  if (!state.currentProject) {
    empty.textContent = 'Open a project to check SELinux.';
    empty.classList.remove('hidden');
    return;
  }
  if (!s.partitions.length) {
    empty.textContent = 'No unpacked partitions in this project.';
    empty.classList.remove('hidden');
    return;
  }
  empty.classList.add('hidden');
  const disabled = selinuxBusy();
  for (const part of s.partitions) {
    const label = document.createElement('label');
    label.className = 'selinux-partition';
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.checked = s.selectedPartitions.has(part.name);
    cb.disabled = disabled;
    cb.addEventListener('change', () => {
      if (cb.checked) s.selectedPartitions.add(part.name);
      else s.selectedPartitions.delete(part.name);
      s.report = null;
      s.fixPlan = null;
      s.message = '';
      s.messageError = false;
      renderSelinux();
    });
    const name = document.createElement('span');
    name.className = 'selinux-partition-name';
    name.textContent = part.name;
    label.append(cb, name);
    if (part.hasSelinux) {
      const tag = document.createElement('span');
      tag.className = 'selinux-partition-tag';
      tag.textContent = 'etc/selinux';
      label.append(tag);
    }
    box.appendChild(label);
  }
}

function renderSelinuxControls() {
  const s = state.selinux;
  const hasProject = !!state.currentProject;
  const busy = selinuxBusy();
  const canRun = hasProject && !busy && s.partitions.length > 0 && s.selectedPartitions.size > 0;
  if (els.selinuxRun) {
    (els.selinuxRun as HTMLButtonElement).disabled = !canRun;
    if (els.selinuxRunLabel) {
      els.selinuxRunLabel.textContent = s.checking
        ? 'Checking…'
        : s.planning
          ? 'Preparing…'
          : s.applying
            ? 'Applying…'
            : s.report
              ? 'Re-check'
              : 'Check';
    }
  }
  const showFix = !!s.report && selinuxHasFixable();
  els.selinuxFix?.classList.toggle('hidden', !showFix);
  if (els.selinuxFix) {
    (els.selinuxFix as HTMLButtonElement).disabled = busy || !showFix;
  }
  els.selinuxBackground?.classList.toggle('hidden', !busy);
  if (els.selinuxPartitionsAll) {
    (els.selinuxPartitionsAll as HTMLButtonElement).disabled =
      !hasProject || busy || !s.partitions.length;
    const allSelected = s.partitions.length > 0 && s.partitions.every((p) => s.selectedPartitions.has(p.name));
    els.selinuxPartitionsAll.textContent = allSelected ? 'None' : 'All';
  }
}

function renderSelinux() {
  if (els.selinuxProject) {
    els.selinuxProject.textContent = state.currentProject ? state.currentProject.name : 'No project open';
  }
  renderSelinuxPartitions();
  renderSelinuxControls();
  renderSelinuxStatus();
  renderSelinuxNotes();
  renderSelinuxTable();
  renderSelinuxLog();
  renderSelinuxProgress();
}

async function openSelinuxChecker() {
  const s = state.selinux;
  s.open = true;
  els.selinuxOverlay?.classList.add('active');

  if (!state.currentProject) {
    s.projectName = '';
    s.partitions = [];
    s.selectedPartitions.clear();
    s.report = null;
    s.fixPlan = null;
    s.message = 'Open a project to check SELinux.';
    s.messageError = false;
    renderSelinux();
    try {
      const settings = await invoke<SelinuxSettings>('selinux_get_settings');
      s.settings = { ...emptySelinuxSettings(), ...(settings || {}) };
    } catch (err) {
      console.error('Failed to load SELinux settings:', err);
    }
    return;
  }

  if (selinuxBusy()) {
    renderSelinux();
    return;
  }

  const name = state.currentProject.name || '';
  const sameProject = s.projectName === name;
  if (!sameProject) {
    s.projectName = name;
    s.report = null;
    s.fixPlan = null;
    s.message = '';
    s.messageError = false;
  }

  s.message = 'Loading partitions…';
  s.messageError = false;
  renderSelinux();

  try {
    const [settings, partitions] = await Promise.all([
      invoke<SelinuxSettings>('selinux_get_settings'),
      invoke<SelinuxPartition[]>('selinux_list_partitions', { projectName: name }),
    ]);
    s.settings = { ...emptySelinuxSettings(), ...(settings || {}) };
    s.partitions = Array.isArray(partitions) ? partitions : [];
    const names = s.partitions.map((p) => p.name);
    const defaults = s.partitions.filter((p) => p.hasSelinux).map((p) => p.name);
    const defaultSelection = defaults.length ? defaults : names;
    if (sameProject && s.selectedPartitions.size) {
      const kept = names.filter((n) => s.selectedPartitions.has(n));
      s.selectedPartitions = new Set(kept.length ? kept : defaultSelection);
    } else {
      s.selectedPartitions = new Set(defaultSelection);
    }
    s.message = '';
  } catch (err) {
    console.error('Failed to load SELinux info:', err);
    s.partitions = [];
    s.selectedPartitions.clear();
    s.message = `Failed to load partitions: ${errorText(err)}`;
    s.messageError = true;
  }
  renderSelinux();
}

function closeSelinuxChecker() {
  state.selinux.open = false;
  els.selinuxOverlay?.classList.remove('active');
}

function toggleAllSelinuxPartitions() {
  const s = state.selinux;
  if (selinuxBusy() || !s.partitions.length) return;
  const allSelected = s.partitions.every((p) => s.selectedPartitions.has(p.name));
  if (allSelected) {
    s.selectedPartitions.clear();
  } else {
    for (const p of s.partitions) s.selectedPartitions.add(p.name);
  }
  s.report = null;
  s.fixPlan = null;
  s.message = '';
  s.messageError = false;
  renderSelinux();
}

async function runSelinuxCheck() {
  const s = state.selinux;
  if (!state.currentProject || selinuxBusy()) return;
  const projectName = state.currentProject.name;
  const partitions = Array.from(s.selectedPartitions);
  if (!partitions.length) {
    s.message = 'Select at least one partition.';
    s.messageError = true;
    renderSelinux();
    return;
  }

  s.checking = true;
  s.report = null;
  s.fixPlan = null;
  s.lastApplied = null;
  s.message = '';
  s.messageError = false;
  s.progress = 0;
  s.progressStage = 'Starting check';
  renderSelinux();

  try {
    const report = await invoke<any>('selinux_check', {
      projectName,
      partitions,
      options: { ...s.settings },
    }, {
      restore: () => restoreSelinuxCheckerTask(projectName),
      restoreLabel: 'Open checker',
    });
    s.report = report || null;
    if (!s.report) {
      s.message = 'The check returned no result.';
      s.messageError = true;
    }
  } catch (err) {
    if (isCancelledError(err)) {
      s.message = 'Check cancelled';
      s.messageError = false;
    } else {
      console.error('SELinux check failed:', err);
      s.message = `Check failed: ${errorText(err)}`;
      s.messageError = true;
    }
  } finally {
    s.checking = false;
    s.progressStage = '';
    renderSelinux();
  }
}

function openSelinuxSettings() {
  const s = state.selinux;
  (els.selinuxSettingStrict as HTMLInputElement).checked = s.settings.strictNeverallow;
  (els.selinuxSettingAllowPlat as HTMLInputElement).checked = s.settings.allowPlatEdits;
  (els.selinuxSettingLabels as HTMLInputElement).checked = s.settings.checkLabels;
  (els.selinuxSettingTools as HTMLInputElement).value = s.settings.toolDir || '';
  if (els.selinuxSettingsNote) {
    els.selinuxSettingsNote.textContent = '';
    els.selinuxSettingsNote.classList.remove('error');
  }
  els.modalSelinuxSettings?.classList.add('active');
}

function closeSelinuxSettings() {
  els.modalSelinuxSettings?.classList.remove('active');
}

async function browseSelinuxTools() {
  const input = els.selinuxSettingTools as HTMLInputElement;
  try {
    const dir = await pickDirectory('Select the SELinux tools folder', input.value.trim() || state.kitchenPath);
    if (dir) input.value = dir;
  } catch (err) {
    console.error('Failed to choose tools folder:', err);
    alertError(err);
  }
}

async function saveSelinuxSettings() {
  const s = state.selinux;
  const next: SelinuxSettings = {
    strictNeverallow: (els.selinuxSettingStrict as HTMLInputElement).checked,
    allowPlatEdits: (els.selinuxSettingAllowPlat as HTMLInputElement).checked,
    checkLabels: (els.selinuxSettingLabels as HTMLInputElement).checked,
    toolDir: (els.selinuxSettingTools as HTMLInputElement).value.trim(),
  };
  const note = els.selinuxSettingsNote;
  if (note) {
    note.textContent = 'Saving…';
    note.classList.remove('error');
  }
  try {
    await invoke('selinux_set_settings', { settings: next });
  } catch (err) {
    console.error('Failed to save SELinux settings:', err);
    if (note) {
      note.textContent = errorText(err);
      note.classList.add('error');
    }
    return;
  }

  const previous = s.settings;
  s.settings = next;
  const reportRelevantChanged =
    previous.strictNeverallow !== next.strictNeverallow ||
    previous.checkLabels !== next.checkLabels ||
    previous.toolDir !== next.toolDir;
  if (reportRelevantChanged) {
    s.report = null;
    s.fixPlan = null;
    s.message = 'Settings saved. Run the check again.';
    s.messageError = false;
  }
  closeSelinuxSettings();
  if (note) note.textContent = '';
  renderSelinux();
}

function setSelinuxFixStatus(text: string, error = false) {
  const el = els.selinuxFixStatus;
  if (!el) return;
  el.textContent = text;
  el.classList.toggle('error', error);
}

function renderSelinuxFixButtons() {
  const s = state.selinux;
  const busy = s.applying;
  if (els.selinuxFixCancel) (els.selinuxFixCancel as HTMLButtonElement).disabled = busy;
  els.selinuxFixBackground?.classList.toggle('hidden', !busy);
  if (els.selinuxFixApply) {
    (els.selinuxFixApply as HTMLButtonElement).disabled =
      busy || !Array.isArray(s.fixPlan?.changes) || !s.fixPlan.changes.length;
  }
}

function renderSelinuxDiff(change: any) {
  const pre = els.selinuxFixDiff;
  if (!pre) return;
  const diff = typeof change?.diff === 'string' ? change.diff : '';
  if (!diff) {
    pre.textContent = '';
    return;
  }
  pre.innerHTML = diff
    .split('\n')
    .map((line: string) => {
      const escaped = escapeHtml(line);
      if (line.startsWith('+++') || line.startsWith('---')) {
        return `<span class="selinux-diff-head">${escaped}</span>`;
      }
      if (line.startsWith('@@')) {
        return `<span class="selinux-diff-hunk">${escaped}</span>`;
      }
      if (line.startsWith('+')) {
        return `<span class="selinux-diff-add">${escaped}</span>`;
      }
      if (line.startsWith('-')) {
        return `<span class="selinux-diff-del">${escaped}</span>`;
      }
      return escaped;
    })
    .join('\n');
  pre.scrollTop = 0;
}

function renderSelinuxFixPlan() {
  const s = state.selinux;
  const list = els.selinuxFixList;
  if (!list) return;
  list.innerHTML = '';
  const changes: any[] = Array.isArray(s.fixPlan?.changes) ? s.fixPlan.changes : [];
  if (!changes.length) {
    renderSelinuxDiff(null);
    renderSelinuxFixButtons();
    return;
  }
  if (s.fixSelected < 0 || s.fixSelected >= changes.length) s.fixSelected = 0;
  changes.forEach((change, index) => {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `selinux-fix-item${index === s.fixSelected ? ' selected' : ''}`;
    const path = document.createElement('span');
    path.className = 'selinux-fix-item-path';
    path.textContent = change.rel_path || change.path || '';
    const action = document.createElement('span');
    action.className = 'selinux-fix-item-action';
    action.textContent = change.action || '';
    btn.append(path, action);
    btn.addEventListener('click', () => {
      if (state.selinux.applying) return;
      state.selinux.fixSelected = index;
      renderSelinuxFixPlan();
    });
    list.appendChild(btn);
  });
  renderSelinuxDiff(changes[s.fixSelected]);
  renderSelinuxFixButtons();
  setSelinuxFixStatus(
    `Files to change: ${changes.length}. A backup will be created before editing.`,
  );
}

function closeSelinuxFixModal() {
  if (state.selinux.applying) return;
  state.selinux.fixPlan = null;
  els.modalSelinuxFix?.classList.remove('active');
  renderSelinux();
}

async function openSelinuxFix() {
  const s = state.selinux;
  if (!state.currentProject || selinuxBusy() || !selinuxHasFixable()) return;
  const projectName = state.currentProject.name;
  const partitions = Array.from(s.selectedPartitions);
  if (!partitions.length) return;

  s.planning = true;
  s.message = '';
  s.messageError = false;
  renderSelinux();

  try {
    const plan = await invoke<any>('selinux_plan', {
      projectName,
      partitions,
      options: { ...s.settings },
    }, {
      restore: () => restoreSelinuxPlanTask(projectName),
      restoreLabel: 'Open fix plan',
    });
    s.fixPlan = plan || { changes: [] };
    s.fixSelected = 0;
    s.planning = false;
    renderSelinux();
    if (!Array.isArray(s.fixPlan?.changes) || !s.fixPlan.changes.length) {
      let text = 'No automatic fixes found.';
      if (!s.settings.allowPlatEdits) {
        text += ' The changes may touch plat_sepolicy — enable “Allow plat_sepolicy edits” in settings.';
      }
      s.message = text;
      s.messageError = false;
      renderSelinux();
      return;
    }
    // Если окно успели свернуть в фон, не открываем модалку поверх
    // приложения: её покажет кнопка возврата в доке задач.
    if (state.selinux.open) {
      renderSelinuxFixPlan();
      els.modalSelinuxFix?.classList.add('active');
    }
  } catch (err) {
    s.planning = false;
    if (isCancelledError(err)) {
      s.message = 'Fix plan cancelled';
      s.messageError = false;
    } else {
      console.error('Failed to build SELinux fix plan:', err);
      s.message = `Failed to build a fix plan: ${errorText(err)}`;
      s.messageError = true;
    }
    renderSelinux();
  }
}

function renderSelinuxAppliedReport(applied: any[], backupDir: string | null) {
  const list = els.selinuxAppliedList;
  if (list) {
    list.innerHTML = '';
    const changes = Array.isArray(applied) ? applied : [];
    if (!changes.length) {
      const empty = document.createElement('div');
      empty.className = 'selinux-applied-item';
      empty.textContent = 'No changes.';
      list.appendChild(empty);
    } else {
      for (const change of changes) {
        const item = document.createElement('div');
        item.className = 'selinux-applied-item';
        const path = document.createElement('span');
        path.className = 'selinux-applied-path';
        path.textContent = change.rel_path || change.path || '';
        const action = document.createElement('span');
        action.className = 'selinux-applied-action';
        action.textContent = change.action || '';
        item.append(path, action);
        list.appendChild(item);
      }
    }
  }
  if (els.selinuxBackupPath) els.selinuxBackupPath.textContent = backupDir || '—';
  const info = selinuxStatusInfo();
  if (els.selinuxAppliedStatus) {
    els.selinuxAppliedStatus.textContent = `Re-check: ${info.text}`;
    els.selinuxAppliedStatus.className = `selinux-applied-status ${info.tone}`;
  }
}

function showSelinuxAppliedReport(applied: any[], backupDir: string | null) {
  const changes = Array.isArray(applied) ? applied : [];
  state.selinux.lastApplied = { applied: changes, backupDir };
  renderSelinuxAppliedReport(changes, backupDir);
  // Если проверка шла в фоне, отчёт ждёт кнопки возврата в доке задач.
  if (state.selinux.open) els.modalSelinuxApplied?.classList.add('active');
}

/// Открывает окно SELinux Checker без перезагрузки списка разделов:
/// нужно, чтобы вернуть в фон операцию проверки или план правок.
function showSelinuxOverlay() {
  state.selinux.open = true;
  els.selinuxOverlay?.classList.add('active');
  renderSelinux();
}

function restoreSelinuxCheckerTask(projectName: string) {
  if (!state.currentProject || state.currentProject.name !== projectName) {
    void uiAlert(`Open the project “${projectName}” to return to this task.`);
    return;
  }
  showSelinuxOverlay();
}

function restoreSelinuxPlanTask(projectName: string) {
  if (!state.currentProject || state.currentProject.name !== projectName) {
    void uiAlert(`Open the project “${projectName}” to return to this task.`);
    return;
  }
  showSelinuxOverlay();
  const s = state.selinux;
  if (!s.planning && Array.isArray(s.fixPlan?.changes) && s.fixPlan.changes.length) {
    renderSelinuxFixPlan();
    els.modalSelinuxFix?.classList.add('active');
  }
}

function restoreSelinuxApplyTask(projectName: string) {
  if (!state.currentProject || state.currentProject.name !== projectName) {
    void uiAlert(`Open the project “${projectName}” to return to this task.`);
    return;
  }
  showSelinuxOverlay();
  const s = state.selinux;
  if (s.applying && s.fixPlan) {
    renderSelinuxFixPlan();
    setSelinuxFixStatus('Applying fixes…');
    els.modalSelinuxFix?.classList.add('active');
  } else if (s.lastApplied) {
    renderSelinuxAppliedReport(s.lastApplied.applied, s.lastApplied.backupDir);
    els.modalSelinuxApplied?.classList.add('active');
  }
  // Если сейчас идёт автоматический re-check, отчёт откроется сам,
  // когда проверка закончится: окно уже открыто.
}

function runSelinuxInBackground() {
  const s = state.selinux;
  if (!s.open || !selinuxBusy()) return;
  closeSelinuxChecker();
  revealTaskDock();
}

function runSelinuxFixInBackground() {
  const s = state.selinux;
  if (!s.applying) return;
  els.modalSelinuxFix?.classList.remove('active');
  closeSelinuxChecker();
  revealTaskDock();
}

async function applySelinuxFix() {
  const s = state.selinux;
  const plan = s.fixPlan;
  if (!state.currentProject || !plan || !Array.isArray(plan.changes) || !plan.changes.length || s.applying) {
    return;
  }
  const projectName = state.currentProject.name;
  const partitions = Array.from(s.selectedPartitions);
  s.applying = true;
  s.lastApplied = null;
  renderSelinuxFixButtons();
  setSelinuxFixStatus('Applying fixes…');

  let applied: any[] = plan.changes;
  let backupDir: string | null = null;
  try {
    const result = await invoke<any>('selinux_apply', {
      projectName,
      partitions,
      plan,
    }, {
      restore: () => restoreSelinuxApplyTask(projectName),
      restoreLabel: 'Open SELinux result',
    });
    if (Array.isArray(result?.applied)) applied = result.applied;
    if (typeof result?.backupDir === 'string') backupDir = result.backupDir;
  } catch (err) {
    s.applying = false;
    if (isCancelledError(err)) {
      s.message = 'Applying fixes cancelled';
      s.messageError = false;
      renderSelinux();
      if (els.modalSelinuxFix?.classList.contains('active')) {
        renderSelinuxFixButtons();
        setSelinuxFixStatus('Applying fixes cancelled');
      }
      return;
    }
    console.error('Failed to apply SELinux fixes:', err);
    s.message = `Failed to apply fixes: ${errorText(err)}`;
    s.messageError = true;
    renderSelinux();
    if (els.modalSelinuxFix?.classList.contains('active')) {
      renderSelinuxFixButtons();
      setSelinuxFixStatus(`Failed to apply fixes: ${errorText(err)}`, true);
    }
    return;
  }

  s.applying = false;
  s.fixPlan = null;
  els.modalSelinuxFix?.classList.remove('active');
  // Auto re-check after applying changes, если пользователь не сменил проект.
  if (state.currentProject?.name === projectName) {
    await runSelinuxCheck();
  }
  showSelinuxAppliedReport(applied, backupDir);
}

// ─── Navigation ───────────────────────────────────────────────────────
const reducedMotionQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
let viewLeaveTimer: number | null = null;

function cancelViewTransition() {
  if (viewLeaveTimer !== null) {
    window.clearTimeout(viewLeaveTimer);
    viewLeaveTimer = null;
  }
  document.querySelectorAll<HTMLElement>('.view.leaving, .view.entering').forEach((view) => {
    view.classList.remove('leaving', 'entering');
  });
}

function switchView(viewName: ViewName) {
  state.currentView = viewName;

  const nextView = document.getElementById(VIEW_IDS[viewName]);
  const previousViews = Array.from(document.querySelectorAll<HTMLElement>('.view.active'))
    .filter((view) => view !== nextView);

  cancelViewTransition();

  if (previousViews.length > 0 && els.mainContent) {
    els.mainContent.scrollTop = 0;
  }

  const animate = previousViews.length > 0
    && !reducedMotionQuery.matches
    && !document.documentElement.classList.contains('reduced-motion');

  if (!animate) {
    // Вкладок может быть больше двух, поэтому переключаем по карте
    // идентификаторов, а не попарно.
    for (const [name, id] of Object.entries(VIEW_IDS)) {
      document.getElementById(id)?.classList.toggle('active', name === viewName);
    }
  } else {
    for (const view of previousViews) {
      view.classList.remove('active');
      view.classList.add('leaving');
    }

    if (nextView) {
      nextView.classList.add('entering', 'active');
      // Фиксируем стартовое состояние (blur + сдвиг), иначе transition
      // не запустится: браузер склеит оба класса в один кадр.
      void nextView.offsetWidth;
      nextView.classList.remove('entering');
    }

    viewLeaveTimer = window.setTimeout(() => {
      viewLeaveTimer = null;
      document.querySelectorAll<HTMLElement>('.view.leaving').forEach((view) => {
        view.classList.remove('leaving');
      });
    }, 330);
  }

  document.querySelectorAll('.nav-tab').forEach((tab) => {
    const active = (tab as HTMLElement).dataset.tab === viewName;
    tab.classList.toggle('active', active);
    tab.setAttribute('aria-current', active ? 'page' : 'false');
  });
}

// ─── Progress ─────────────────────────────────────────────────────────
function showProgress(real = false) {
  els.progressContainer!.classList.add('active');
  (els.progressBar as HTMLElement).style.width = '0%';
  setProgressLabel('');
  state.progress = 0;
  state.usingRealProgress = real;

  if (state.progressInterval) {
    clearInterval(state.progressInterval);
    state.progressInterval = null;
  }

  if (!real) {
    state.progressInterval = setInterval(() => {
      if (state.progress < 90) {
        state.progress += Math.random() * 10;
        (els.progressBar as HTMLElement).style.width = `${state.progress}%`;
      }
    }, 200);
  }
}

function setProgress(percent: number) {
  state.progress = Math.max(0, Math.min(100, percent));
  els.progressContainer!.classList.add('active');
  (els.progressBar as HTMLElement).style.width = `${state.progress}%`;
}

function hideProgress() {
  if (state.progressInterval) {
    clearInterval(state.progressInterval);
    state.progressInterval = null;
  }
  (els.progressBar as HTMLElement).style.width = '100%';
  setTimeout(() => {
    els.progressContainer!.classList.remove('active');
    (els.progressBar as HTMLElement).style.width = '0%';
    setProgressLabel('');
  }, 400);
}

function beginApkProgress() {
  state.apkProgressActive = true;
  showProgress(true);
}

function endApkProgress() {
  state.apkProgressActive = false;
  hideProgress();
}

// Упаковка шлёт реальные стадии, поэтому под полосой показываем, что
// сейчас происходит: «Scanning directory», «Applying fs_config» и т.п.
function setProgressLabel(text: string) {
  if (els.progressLabel) els.progressLabel.textContent = text;
}

// ─── Task list (bottom-right dock) ────────────────────────────────────
const TASK_DONE_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12"/></svg>';
const TASK_ERROR_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><line x1="12" y1="7.5" x2="12" y2="13"/><line x1="12" y1="16.5" x2="12.01" y2="16.5"/></svg>';
const TASK_CANCELLED_ICON =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><line x1="9" y1="9" x2="15" y2="15"/><line x1="15" y1="9" x2="9" y2="15"/></svg>';

function taskFileLabel(path: unknown): string {
  const text = typeof path === 'string' ? path : '';
  const trimmed = text.replace(/[\\/]+$/, '');
  return trimmed.split(/[\\/]/).pop() || text || 'file';
}

function withTaskAttr(text: string): string {
  return escapeHtml(text).replace(/"/g, '&quot;');
}

/// Какие команды бэкенда стоит показывать в тасклисте и как их назвать.
function taskForCommand(
  cmd: string,
  args?: Record<string, unknown>,
): { title: string; detail: string; event: TaskEvent } | null {
  const a = (args || {}) as any;

  switch (cmd) {
    case 'unpack_image':
      return {
        title: `Unpack ${taskFileLabel(a.path)}`,
        detail: 'Extracting image contents',
        event: null,
      };
    case 'extract_super_partitions': {
      const count = Array.isArray(a.partitions) ? a.partitions.length : 0;
      return {
        title: count
          ? `Extract ${count} Super partition${count === 1 ? '' : 's'}`
          : 'Extract Super',
        detail: taskFileLabel(a.path),
        event: 'super',
      };
    }
    case 'pack_super': {
      const layouts: Record<string, string> = {
        'a-only': 'A-only',
        ab: 'A/B',
        'virtual-ab': 'Virtual A/B',
      };
      const layout = layouts[String(a.layout || '')] || String(a.layout || 'Super');
      return {
        title: `Pack ${a.outputName || 'Super'}`,
        detail: `Super · ${layout}`,
        event: 'pack',
      };
    }
    case 'import_images': {
      const count = Array.isArray(a.sources) ? a.sources.length : 0;
      return {
        title: count ? `Import ${count} file${count === 1 ? '' : 's'}` : 'Import images',
        detail: 'Copying into the project',
        event: null,
      };
    }
    case 'pack_section': {
      const format = String(a.format || '').toUpperCase() || 'IMAGE';
      let detail = format;
      if (format === 'EROFS') {
        detail += ` · lz4hc level ${a.compressionLevel ?? 9}`;
      }
      return {
        title: `Pack ${a.outputName || 'section'}`,
        detail,
        event: 'pack',
      };
    }
    case 'extract_image_files': {
      const count = Array.isArray(a.paths) ? a.paths.length : 0;
      return {
        title: count ? `Extract ${count} item${count === 1 ? '' : 's'}` : 'Extract image contents',
        detail: taskFileLabel(a.path),
        event: 'pack',
      };
    }
    case 'apk_disassemble':
      return {
        title: `Disassemble ${taskFileLabel(a.path)}`,
        detail: 'APKEditor · smali',
        event: 'apk',
      };
    case 'apk_build':
      return {
        title: `Build ${taskFileLabel(a.path)}`,
        detail: 'Rebuilding apk',
        event: 'apk',
      };
    case 'apk_resources_table':
      return {
        title: 'Decode resource table',
        detail: taskFileLabel(a.path),
        event: 'apk',
      };
    case 'apk_reset_resources_table':
      return {
        title: 'Reset resource table',
        detail: taskFileLabel(a.path),
        event: 'apk',
      };
    case 'apk_xml_open':
      return {
        title: `Open ${taskFileLabel(a.entry)}`,
        detail: taskFileLabel(a.path),
        event: 'apk',
      };
    case 'apk_xml_reset':
      return {
        title: `Reset ${taskFileLabel(a.entry)}`,
        detail: taskFileLabel(a.path),
        event: 'apk',
      };
    case 'arsc_unpack':
      return {
        title: `Unpack ${taskFileLabel(a.path)}`,
        detail: 'Resource table',
        event: 'apk',
      };
    case 'arsc_pack':
      return {
        title: `Pack ${taskFileLabel(a.path)}`,
        detail: 'Resource table',
        event: 'apk',
      };
    case 'arsc_reset_table':
      return {
        title: `Reset ${taskFileLabel(a.path)}`,
        detail: 'Resource table',
        event: 'apk',
      };
    case 'selinux_check':
      return {
        title: 'SELinux check',
        detail: a.projectName ? String(a.projectName) : 'Checking policy',
        event: 'selinux',
      };
    case 'selinux_plan':
      return {
        title: 'SELinux fix plan',
        detail: a.projectName ? String(a.projectName) : 'Planning fixes',
        event: null,
      };
    case 'selinux_apply':
      return {
        title: 'Apply SELinux fixes',
        detail: a.projectName ? String(a.projectName) : 'Writing changes',
        event: null,
      };
    case 'import_plugin':
      return {
        title: `Add plugin ${taskFileLabel(a.path)}`,
        detail: 'Plugin library',
        event: null,
      };
    case 'delete_plugin':
      return {
        title: 'Delete plugin',
        detail: a.pluginId ? String(a.pluginId) : 'Plugin library',
        event: null,
      };
    case 'apply_plugin':
      return {
        title: `Apply ${a.pluginId ? String(a.pluginId) : 'plugin'}`,
        detail: a.projectName ? `Project ${String(a.projectName)}` : 'Overlay files',
        event: null,
      };
    case 'unapply_plugin':
      return {
        title: `Remove ${a.pluginId ? String(a.pluginId) : 'plugin'}`,
        detail: a.projectName ? `Project ${String(a.projectName)}` : 'Restoring files',
        event: null,
      };
    default:
      return null;
  }
}

interface KitchenTaskSpec {
  title: string;
  detail: string;
  event: TaskEvent;
  stage?: string;
  progress?: number | null;
  cancellable?: boolean;
}

function addKitchenTask(spec: KitchenTaskSpec, extras?: TaskExtras): KitchenTask {
  const task: KitchenTask = {
    id: ++state.taskSeq,
    title: spec.title,
    detail: spec.detail,
    status: 'running',
    stage: spec.stage || '',
    progress: spec.progress ?? null,
    event: spec.event,
    startedAt: Date.now(),
    finishedAt: null,
    error: '',
    cancellable: !!spec.cancellable,
    cancelRequested: false,
    restore: extras?.restore,
    restoreLabel: extras?.restoreLabel || 'Open',
    restoreWhenDone: extras?.restoreWhenDone,
  };
  state.tasks.unshift(task);

  // Завершённые задачи не копим без предела.
  if (state.tasks.length > 40) {
    for (let i = state.tasks.length - 1; i >= 0 && state.tasks.length > 40; i--) {
      if (state.tasks[i].status !== 'running') state.tasks.splice(i, 1);
    }
  }

  renderTaskDock();
  return task;
}

function startTaskForCommand(
  cmd: string,
  args?: Record<string, unknown>,
  extras?: TaskExtras,
): KitchenTask | null {
  const spec = taskForCommand(cmd, args);
  if (!spec) return null;
  spec.cancellable = PROGRESS_TASK_COMMANDS.has(cmd);
  return addKitchenTask(spec, extras);
}

function finishKitchenTask(id: number) {
  const task = state.tasks.find((t) => t.id === id);
  if (!task || task.status !== 'running') return;
  task.status = 'done';
  task.finishedAt = Date.now();
  task.progress = 100;
  renderTaskDock();
}

function failKitchenTask(id: number, message: string) {
  const task = state.tasks.find((t) => t.id === id);
  if (!task || task.status !== 'running') return;
  task.status = 'error';
  task.finishedAt = Date.now();
  task.error = message || 'Task failed';
  task.progress = null;
  renderTaskDock();
}

function markKitchenTaskCancelled(id: number) {
  const task = state.tasks.find((t) => t.id === id);
  if (!task || task.status !== 'running') return;
  task.status = 'cancelled';
  task.finishedAt = Date.now();
  task.error = '';
  task.progress = null;
  renderTaskDock();
}

async function cancelKitchenTask(id: number) {
  const task = state.tasks.find((t) => t.id === id);
  if (!task || task.status !== 'running' || !task.cancellable || task.cancelRequested) return;
  task.cancelRequested = true;
  renderTaskDock();
  try {
    await invoke('cancel_task', { taskId: id }, { skipTask: true });
  } catch (err) {
    console.error('Failed to cancel task:', err);
    if (task.status === 'running') {
      task.cancelRequested = false;
      renderTaskDock();
    }
  }
}

function updateTaskFromEvent(
  event: TaskEvent,
  stage: string,
  percent: number | null,
  taskId?: number | null,
) {
  if (!event) return;
  // События прогресса привязаны к конкретной задаче: иначе фоновая
  // сборка перетягивала бы прогресс на чужую операцию.
  if (typeof taskId !== 'number' || !Number.isFinite(taskId)) return;
  const task = state.tasks.find((t) => t.id === taskId && t.status === 'running');
  if (!task) return;

  if (stage) task.stage = stage;
  if (typeof percent === 'number' && Number.isFinite(percent)) {
    task.progress = Math.max(0, Math.min(100, percent));
  }
  renderTaskDock();
}

function syncTaskDockAria(forced?: boolean) {
  const dock = els.taskDock;
  const tab = els.taskDockTab;
  if (!dock || !tab) return;
  const expanded = forced ?? (dock.classList.contains('open') || dock.matches(':hover'));
  tab.setAttribute('aria-expanded', String(expanded));
}

/// Показывает док задач, когда операция уходит в фон: так видно, куда
/// переехал прогресс и что задача продолжает работать.
function revealTaskDock() {
  const dock = els.taskDock;
  if (!dock) return;
  dock.classList.add('open');
  syncTaskDockAria(true);
}

interface TaskItemView {
  root: HTMLDivElement;
  icon: HTMLSpanElement;
  title: HTMLSpanElement;
  cancel: HTMLButtonElement;
  restore: HTMLButtonElement;
  time: HTMLSpanElement;
  detail: HTMLDivElement;
  progress: HTMLDivElement;
  progressBar: HTMLDivElement;
  status: TaskStatus | null;
  titleText: string;
  detailText: string;
  timeText: string;
  cancelState: string;
  restoreState: string;
  progressVisible: boolean;
  progressValue: number | null;
}

const taskItemViews = new Map<number, TaskItemView>();
let taskDockHeightReady = false;
let taskClockTimer: number | null = null;

function createTaskItemView(): TaskItemView {
  const root = document.createElement('div');
  root.className = 'task-item';
  root.setAttribute('role', 'listitem');

  const icon = document.createElement('span');
  icon.className = 'task-item-icon';

  const body = document.createElement('div');
  body.className = 'task-item-body';

  const top = document.createElement('div');
  top.className = 'task-item-top';

  const title = document.createElement('span');
  title.className = 'task-item-title';

  const cancel = document.createElement('button');
  cancel.className = 'task-item-action task-item-cancel';
  cancel.type = 'button';
  cancel.title = 'Cancel task';
  cancel.hidden = true;

  const restore = document.createElement('button');
  restore.className = 'task-item-action';
  restore.type = 'button';
  restore.hidden = true;

  const time = document.createElement('span');
  time.className = 'task-item-time';

  top.append(title, cancel, restore, time);

  const detail = document.createElement('div');
  detail.className = 'task-item-detail';
  detail.hidden = true;

  const progress = document.createElement('div');
  progress.className = 'task-item-progress';
  progress.hidden = true;
  const progressBar = document.createElement('div');
  progressBar.className = 'task-item-progress-bar';
  progress.appendChild(progressBar);

  body.append(top, detail, progress);
  root.append(icon, body);

  return {
    root,
    icon,
    title,
    cancel,
    restore,
    time,
    detail,
    progress,
    progressBar,
    status: null,
    titleText: '',
    detailText: '',
    timeText: '',
    cancelState: '',
    restoreState: '',
    progressVisible: false,
    progressValue: null,
  };
}

/// Обновляет существующую строку задачи на месте, чтобы анимация спиннера
/// не перезапускалась при каждом событии прогресса. Возвращает true, если
/// изменилось что-то, влияющее на высоту списка.
function updateTaskItemView(view: TaskItemView, task: KitchenTask): boolean {
  let layoutChanged = false;

  if (view.status !== task.status) {
    view.status = task.status;
    layoutChanged = true;
    view.root.className = `task-item ${task.status}`;
    view.icon.innerHTML = task.status === 'running'
      ? '<span class="task-spinner" aria-hidden="true"></span>'
      : task.status === 'done'
        ? TASK_DONE_ICON
        : task.status === 'cancelled'
          ? TASK_CANCELLED_ICON
          : TASK_ERROR_ICON;
  }

  if (view.titleText !== task.title) {
    view.titleText = task.title;
    view.title.textContent = task.title;
    view.title.title = task.title;
  }

  let detail = task.detail;
  if (task.status === 'error') {
    detail = task.error || 'Failed';
  } else if (task.status === 'cancelled') {
    detail = 'Cancelled';
  } else if (task.status === 'running') {
    const stage = task.stage || task.detail;
    detail = stage && task.progress !== null
      ? `${stage} · ${Math.round(task.progress)}%`
      : stage;
  }
  if (view.detailText !== detail) {
    view.detailText = detail;
    view.detail.textContent = detail;
    view.detail.title = detail;
    const hidden = !detail;
    if (view.detail.hidden !== hidden) {
      view.detail.hidden = hidden;
      layoutChanged = true;
    }
  }

  const date = new Date(task.startedAt);
  const elapsed = formatElapsed((task.finishedAt ?? Date.now()) - task.startedAt);
  const time = task.status === 'running'
    ? elapsed
    : `${elapsed} · ${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
  if (view.timeText !== time) {
    view.timeText = time;
    view.time.textContent = time;
    view.time.title = `Started ${date.toLocaleString()}`;
  }

  const cancelVisible = task.status === 'running' && task.cancellable;
  const cancelStopping = cancelVisible && task.cancelRequested;
  const cancelState = cancelVisible ? (cancelStopping ? 'stopping' : 'idle') : '';
  if (view.cancelState !== cancelState) {
    view.cancelState = cancelState;
    view.cancel.hidden = !cancelVisible;
    if (cancelVisible) {
      view.cancel.disabled = cancelStopping;
      view.cancel.textContent = cancelStopping ? 'Stopping…' : 'Cancel';
      if (cancelStopping) delete view.cancel.dataset.taskCancel;
      else view.cancel.dataset.taskCancel = String(task.id);
    } else {
      view.cancel.disabled = false;
      view.cancel.textContent = 'Cancel';
      delete view.cancel.dataset.taskCancel;
    }
  }

  const canRestore = !!task.restore && (!task.restoreWhenDone || task.status !== 'running');
  const restoreLabel = task.restoreLabel || 'Open';
  const restoreState = canRestore ? `${task.id}:${restoreLabel}` : '';
  if (view.restoreState !== restoreState) {
    view.restoreState = restoreState;
    view.restore.hidden = !canRestore;
    if (canRestore) {
      view.restore.dataset.taskRestore = String(task.id);
      view.restore.textContent = restoreLabel;
      view.restore.title = restoreLabel;
    } else {
      delete view.restore.dataset.taskRestore;
      view.restore.textContent = '';
    }
  }

  const progressVisible = task.status === 'running' && task.progress !== null;
  const progressValue = progressVisible
    ? Math.max(0, Math.min(100, task.progress as number))
    : null;
  if (view.progressVisible !== progressVisible) {
    view.progressVisible = progressVisible;
    layoutChanged = true;
    view.progress.hidden = !progressVisible;
    if (!progressVisible) view.progressValue = null;
  }
  if (progressVisible && progressValue !== null && view.progressValue !== progressValue) {
    view.progressValue = progressValue;
    view.progressBar.style.width = `${progressValue}%`;
  }

  return layoutChanged;
}

function renderTaskDock() {
  const dock = els.taskDock;
  if (!dock) return;

  const tasks = state.tasks;
  const active = tasks.filter((t) => t.status === 'running').length;
  const done = tasks.filter((t) => t.status === 'done').length;
  const failed = tasks.filter((t) => t.status === 'error').length;
  const cancelled = tasks.filter((t) => t.status === 'cancelled').length;

  dock.classList.toggle('has-active', active > 0);

  // Обновляем только время у видимых задач, не перерисовывая строки и не
  // перезапуская анимацию прогресса. Завершённые задачи остаются неизменны.
  if (active > 0 && taskClockTimer === null) {
    taskClockTimer = window.setInterval(() => {
      for (const task of state.tasks) {
        if (task.status !== 'running') continue;
        const view = taskItemViews.get(task.id);
        if (view) updateTaskItemView(view, task);
      }
    }, 1000);
  } else if (active === 0 && taskClockTimer !== null) {
    window.clearInterval(taskClockTimer);
    taskClockTimer = null;
  }

  const badge = els.taskDockBadge;
  if (badge) {
    const count = active > 0 ? active : tasks.length;
    badge.textContent = count > 0 ? String(count) : '';
    badge.classList.toggle('hidden', count === 0);
  }

  const summary = els.taskDockSummary;
  if (summary) {
    if (!tasks.length) summary.textContent = '';
    else if (active > 0) summary.textContent = `${active} running`;
    else {
      const parts: string[] = [];
      if (done > 0) parts.push(`${done} done`);
      if (failed > 0) parts.push(`${failed} failed`);
      if (cancelled > 0) parts.push(`${cancelled} cancelled`);
      summary.textContent = parts.join(' · ');
    }
  }

  const clear = els.taskDockClear as HTMLButtonElement | null;
  if (clear) clear.disabled = tasks.every((t) => t.status === 'running');

  const list = els.taskDockList;
  let layoutChanged = false;
  if (list) {
    if (!tasks.length) {
      const alreadyEmpty =
        list.children.length === 1 && list.firstElementChild?.classList.contains('task-empty');
      if (!alreadyEmpty) {
        list.innerHTML = '<div class="task-empty">No tasks yet</div>';
        layoutChanged = true;
      }
      taskItemViews.clear();
    } else {
      if (list.firstElementChild?.classList.contains('task-empty')) {
        list.innerHTML = '';
      }
      const liveIds = new Set(tasks.map((task) => task.id));
      for (const [id, view] of taskItemViews) {
        if (!liveIds.has(id)) {
          view.root.remove();
          taskItemViews.delete(id);
          layoutChanged = true;
        }
      }
      tasks.forEach((task, index) => {
        let view = taskItemViews.get(task.id);
        if (!view) {
          view = createTaskItemView();
          taskItemViews.set(task.id, view);
          layoutChanged = true;
        }
        if (updateTaskItemView(view, task)) layoutChanged = true;
        const current = list.children[index];
        if (current !== view.root) {
          list.insertBefore(view.root, current || null);
          layoutChanged = true;
        }
      });
    }
  }

  const clip = els.taskDockClip;
  const panel = els.taskDockPanel;
  if (clip && panel && (layoutChanged || !taskDockHeightReady)) {
    panel.style.setProperty('--task-dock-height', `${clip.offsetHeight}px`);
    taskDockHeightReady = true;
  }
  syncTaskDockAria();
}

// ─── Helpers ──────────────────────────────────────────────────────────
// Ошибки из Rust приходят сериализованными ({ type, message }) —
// их нельзя показывать через String(err), получится "[object Object]".
function formatElapsed(milliseconds: number): string {
  const seconds = Math.max(0, Math.floor(milliseconds / 1000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const remainingSeconds = seconds % 60;
  if (minutes < 60) return `${minutes}m ${String(remainingSeconds).padStart(2, '0')}s`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h ${String(minutes % 60).padStart(2, '0')}m`;
}

function errorText(err: unknown): string {
  if (typeof err === 'string') return err;
  if (err && typeof err === 'object') {
    const e = err as { message?: string; error?: string };
    if (typeof e.message === 'string' && e.message) return e.message;
    if (typeof e.error === 'string' && e.error) return e.error;
    return JSON.stringify(err);
  }
  return String(err);
}

function isCancelledError(err: unknown): boolean {
  if (err && typeof err === 'object') {
    const e = err as { type?: string; message?: string };
    if (e.type === 'Cancelled') return true;
    if (typeof e.message === 'string' && e.message.startsWith('Cancelled:')) return true;
  }
  if (typeof err === 'string') {
    return err === 'Cancelled' || err.startsWith('Cancelled:');
  }
  return false;
}

/// Ошибки пользователя: отмена задачи — не ошибка, о ней не сообщаем.
function alertError(err: unknown) {
  if (isCancelledError(err)) return;
  void uiAlert(errorText(err), 'Error');
}

function escapeHtml(text: string) {
  if (!text) return '';
  const div = document.createElement('div');
  div.textContent = text;
  return div.innerHTML;
}

function formatSize(bytes: number) {
  if (!bytes || bytes === 0) return '0 B';
  const k = 1024;
  const sizes = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return `${parseFloat((bytes / Math.pow(k, i)).toFixed(2))} ${sizes[i]}`;
}

type ListEnterDirection = 'forward' | 'back' | 'fade';

/// Направление перехода по папкам: глубже — список въезжает справа,
/// на уровень выше — слева, тот же уровень (обновление) — всплывает.
function listEnterDirection(previousPath: string, nextPath: string): ListEnterDirection {
  const depth = (path: string) => path.split(/[\\/]/).filter(Boolean).length;
  const previous = depth(previousPath);
  const next = depth(nextPath);
  if (next > previous) return 'forward';
  if (next < previous) return 'back';
  return 'fade';
}

function animateListEnter(list: HTMLElement, direction: ListEnterDirection) {
  list.classList.remove('list-enter-forward', 'list-enter-back', 'list-enter-fade');
  // Без чтения layout браузер склеивает снятие и добавление класса в один
  // кадр, и анимация не перезапускается при следующем переходе.
  void list.offsetWidth;
  list.classList.add(`list-enter-${direction}`);
}

// ─── Event Listeners ──────────────────────────────────────────────────
function setupEventListeners() {
  document.querySelectorAll('.nav-tab').forEach((tab) => {
    tab.addEventListener('click', async () => {
      const viewName = (tab as HTMLElement).dataset.tab as ViewName;
      if (!(viewName in VIEW_IDS)) return;

      // К «Images» и «Explorer» пускаем только с открытым проектом:
      // иначе там пусто и непонятно, что делать.
      if (
        viewName !== 'projects'
        && viewName !== 'plugins'
        && viewName !== 'tools'
        && viewName !== 'settings'
        && !state.currentProject
      ) return;

      if (!(await confirmEditorDiscard())) return;

      switchView(viewName);
      if (viewName === 'projects') {
        void loadProjects();
      }

      // Проводник читает диск, поэтому перечитываем и разделы, и apk
      // при каждом входе: папка или архив могли появиться с тех пор.
      if (viewName === 'explorer') {
        void refreshExplorerSources();
      }
      if (viewName === 'plugins') {
        void enterPluginsView();
      }
    });
  });

  els.btnPluginsRefresh?.addEventListener('click', () => {
    void enterPluginsView();
  });
  els.btnImportPlugin?.addEventListener('click', () => {
    void importPlugin();
  });
  (els.pluginsProject as HTMLSelectElement | null)?.addEventListener('change', () => {
    const select = els.pluginsProject as HTMLSelectElement;
    state.plugins.selectedProject = select.value;
    state.plugins.list = [];
    state.plugins.sections = [];
    state.plugins.note = null;
    void refreshPlugins();
  });
  els.pluginsList?.addEventListener('click', (e) => {
    const target = e.target as HTMLElement | null;
    const button = target?.closest<HTMLButtonElement>('[data-plugin-action]');
    if (!button || button.disabled) return;
    const action = button.dataset.pluginAction;
    const pluginId = button.dataset.pluginId || '';
    if (!pluginId) return;
    if (action === 'apply') {
      void applySelectedPlugin(pluginId);
    } else if (action === 'unapply') {
      void unapplySelectedPlugin(pluginId);
    } else if (action === 'delete') {
      void deletePluginFromLibrary(pluginId);
    }
  });

  els.toolsSelinuxToggle?.addEventListener('click', () => {
    const toggle = els.toolsSelinuxToggle!;
    const expanded = toggle.getAttribute('aria-expanded') !== 'false';
    toggle.setAttribute('aria-expanded', String(!expanded));
    els.toolsSelinuxItems?.classList.toggle('hidden', expanded);
  });

  els.toolsSuperToggle?.addEventListener('click', () => {
    const toggle = els.toolsSuperToggle!;
    const expanded = toggle.getAttribute('aria-expanded') !== 'false';
    toggle.setAttribute('aria-expanded', String(!expanded));
    els.toolsSuperItems?.classList.toggle('hidden', expanded);
  });

  document
    .querySelector<HTMLElement>('.tool-item[data-tool="super-pack"]')
    ?.addEventListener('click', () => {
      void openSuperPackDialog();
    });

  document
    .querySelector<HTMLElement>('.tool-item[data-tool="super-info"]')
    ?.addEventListener('click', () => {
      void openSuperInfoDialog();
    });

  // ─── SELinux Checker ───────────────────────────────────────────────
  document
    .querySelector<HTMLElement>('.tool-item[data-tool="selinux-checker"]')
    ?.addEventListener('click', () => {
      void openSelinuxChecker();
    });
  els.selinuxClose?.addEventListener('click', closeSelinuxChecker);
  els.selinuxSettingsOpen?.addEventListener('click', openSelinuxSettings);
  els.selinuxRun?.addEventListener('click', () => {
    void runSelinuxCheck();
  });
  els.selinuxFix?.addEventListener('click', () => {
    void openSelinuxFix();
  });
  els.selinuxBackground?.addEventListener('click', runSelinuxInBackground);
  els.selinuxPartitionsAll?.addEventListener('click', toggleAllSelinuxPartitions);

  els.modalSelinuxSettings?.addEventListener('click', (e) => {
    if (e.target === els.modalSelinuxSettings) closeSelinuxSettings();
  });
  els.selinuxSettingsCancel?.addEventListener('click', closeSelinuxSettings);
  els.selinuxSettingsSave?.addEventListener('click', () => {
    void saveSelinuxSettings();
  });
  els.selinuxToolsBrowse?.addEventListener('click', () => {
    void browseSelinuxTools();
  });
  (els.selinuxSettingTools as HTMLInputElement | null)?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      void saveSelinuxSettings();
    }
  });

  els.modalSelinuxFix?.addEventListener('click', (e) => {
    if (e.target === els.modalSelinuxFix) closeSelinuxFixModal();
  });
  els.selinuxFixCancel?.addEventListener('click', closeSelinuxFixModal);
  els.selinuxFixBackground?.addEventListener('click', runSelinuxFixInBackground);
  els.selinuxFixApply?.addEventListener('click', () => {
    void applySelinuxFix();
  });

  const closeAppliedReport = () => els.modalSelinuxApplied?.classList.remove('active');
  els.modalSelinuxApplied?.addEventListener('click', (e) => {
    if (e.target === els.modalSelinuxApplied) closeAppliedReport();
  });
  els.selinuxAppliedClose?.addEventListener('click', closeAppliedReport);

  els.btnNewProject!.addEventListener('click', () => {
    (els.inputProjectName as HTMLInputElement).value = '';
    els.modalCreateProject!.classList.add('active');
    (els.inputProjectName as HTMLInputElement).focus();
  });

  els.btnCancelProject!.addEventListener('click', () => {
    els.modalCreateProject!.classList.remove('active');
  });

  els.btnCancelDeleteProject!.addEventListener('click', () => {
    closeDeleteProjectModal();
  });

  els.btnConfirmDeleteProject!.addEventListener('click', async () => {
    const name = pendingDeleteProject;
    if (!name) return;
    const confirmBtn = els.btnConfirmDeleteProject as HTMLButtonElement;
    const cancelBtn = els.btnCancelDeleteProject as HTMLButtonElement;
    if (confirmBtn.disabled) return;
    confirmBtn.disabled = true;
    cancelBtn.disabled = true;
    try {
      const deleted = await deleteProject(name);
      if (deleted) closeDeleteProjectModal();
    } finally {
      confirmBtn.disabled = false;
      cancelBtn.disabled = false;
    }
  });

  els.modalDeleteProject!.addEventListener('click', (e) => {
    if (e.target === els.modalDeleteProject) closeDeleteProjectModal();
  });

  els.btnCancelDeleteSection!.addEventListener('click', () => {
    closeDeleteSectionModal();
  });

  els.btnConfirmDeleteSection!.addEventListener('click', async () => {
    const section = pendingDeleteSection;
    if (!section) return;
    const confirmBtn = els.btnConfirmDeleteSection as HTMLButtonElement;
    const cancelBtn = els.btnCancelDeleteSection as HTMLButtonElement;
    if (confirmBtn.disabled) return;
    confirmBtn.disabled = true;
    cancelBtn.disabled = true;
    try {
      const deleted = await deleteSection(section);
      if (deleted) closeDeleteSectionModal();
    } finally {
      confirmBtn.disabled = false;
      cancelBtn.disabled = false;
    }
  });

  els.modalDeleteSection!.addEventListener('click', (e) => {
    if (e.target === els.modalDeleteSection) closeDeleteSectionModal();
  });

  els.btnConfirmProject!.addEventListener('click', async () => {
    const name = (els.inputProjectName as HTMLInputElement).value.trim();
    if (!name) return;

    try {
      await createProject(name);
      els.modalCreateProject!.classList.remove('active');
    } catch (err) {
      alertError(err);
    }
  });

  els.btnPickerCancel!.addEventListener('click', () => closePicker(false));
  els.btnPickerClose!.addEventListener('click', () => closePicker(false));
  els.btnPickerConfirm!.addEventListener('click', () => closePicker(true));
  els.modalPicker!.addEventListener('click', (e) => {
    if (e.target === els.modalPicker) closePicker(false);
  });
  els.btnPickerUp!.addEventListener('click', () => {
    if (!pickerBusy && pickerPath && pickerParent && pickerParent !== pickerPath) {
      void loadPickerDir(pickerParent);
    }
  });
  els.pickerPlaces!.addEventListener('click', (e) => {
    const button = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.picker-place[data-place-index]');
    if (!button) return;
    const place = pickerPlaces[Number(button.dataset.placeIndex)];
    if (place) void loadPickerDir(place.path);
  });
  els.pickerCrumbs!.addEventListener('click', (e) => {
    const button = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.picker-crumb[data-crumb-index]');
    if (!button) return;
    const crumb = pickerCrumbPaths[Number(button.dataset.crumbIndex)];
    if (crumb?.path && crumb.path !== pickerPath) void loadPickerDir(crumb.path);
  });
  (els.pickerSearch as HTMLInputElement).addEventListener('input', () => {
    pickerSearch = (els.pickerSearch as HTMLInputElement).value;
    if (pickerPath) renderPickerEntries(null);
  });
  els.pickerList!.addEventListener('click', (e) => {
    // Второй клик двойного нажатия не должен повторно переходить в папку
    // или дважды переключать файл: его обрабатывает только dblclick.
    if (e.detail > 1) return;
    const row = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.picker-row[data-entry-index]');
    if (!row) return;
    const entry = pickerEntries[Number(row.dataset.entryIndex)];
    if (!entry) return;
    if (entry.isDir) {
      void loadPickerDir(entry.path);
      return;
    }
    if (pickerMode !== 'file') return;
    if (pickerMultiple) {
      if (pickerSelected.has(entry.path)) pickerSelected.delete(entry.path);
      else pickerSelected.add(entry.path);
    } else {
      pickerSelected.clear();
      pickerSelected.add(entry.path);
    }
    updatePickerSelectionRows();
    updatePickerUi();
  });
  els.pickerList!.addEventListener('dblclick', (e) => {
    const row = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.picker-row[data-entry-index]');
    if (!row) return;
    const entry = pickerEntries[Number(row.dataset.entryIndex)];
    if (!entry || entry.isDir || pickerMode !== 'file' || pickerMultiple) return;
    pickerSelected.clear();
    pickerSelected.add(entry.path);
    updatePickerSelectionRows();
    updatePickerUi();
    closePicker(true);
  });

  els.btnMessageCancel!.addEventListener('click', () => closeMessageDialog(false));
  els.btnMessageConfirm!.addEventListener('click', () => closeMessageDialog(true));
  els.modalMessage!.addEventListener('click', (e) => {
    if (e.target === els.modalMessage) closeMessageDialog(false);
  });

  (els.inputProjectName as HTMLInputElement).addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      els.btnConfirmProject!.click();
    }
  });

  els.btnBackProjects!.addEventListener('click', async () => {
    if (!(await confirmEditorDiscard())) return;
    state.currentProject = null;
    updateStorageLabel('');
    resetExplorer();
    switchView('projects');
  });

  els.btnImportImages!.addEventListener('click', importImages);
  els.btnImportFolder!.addEventListener('click', importFolder);
  els.btnChangeLocation!.addEventListener('click', changeProjectLocation);
  els.btnSelectAllImages?.addEventListener('click', toggleAllImageSelection);
  els.btnUnpackSelectedImages?.addEventListener('click', () => {
    void unpackSelectedImages();
  });
  els.btnSelectAllSections?.addEventListener('click', () => {
    const names = state.sections
      .map((section: any) => String(section?.name || ''))
      .filter(Boolean);
    const allSelected = names.length > 0 && names.every((name) => state.sectionSelection.has(name));
    if (allSelected) state.sectionSelection.clear();
    else for (const name of names) state.sectionSelection.add(name);
    renderSections();
  });
  els.btnPackSelectedSections?.addEventListener('click', () => {
    const selected = state.sections.filter((section: any) =>
      state.sectionSelection.has(String(section?.name || '')),
    );
    if (selected.length) openPackDialog(selected);
  });

  els.modalCreateProject!.addEventListener('click', (e) => {
    if (e.target === els.modalCreateProject) {
      els.modalCreateProject!.classList.remove('active');
    }
  });

  els.modalImageDetails!.addEventListener('click', (e) => {
    if (e.target === els.modalImageDetails) {
      els.modalImageDetails!.classList.remove('active');
    }
  });

  els.btnCloseImage!.addEventListener('click', () => {
    els.modalImageDetails!.classList.remove('active');
  });

  els.btnUnpackImage!.addEventListener('click', () => {
    if (state.selectedImage) {
      unpackImage(state.selectedImage.path);
    }
  });

  els.btnSuperExtractAll!.addEventListener('click', () => {
    void extractSuperPartitions(true);
  });

  els.btnSuperExtractSelected!.addEventListener('click', () => {
    void extractSuperPartitions(false);
  });

  els.btnSelectAllPartitions!.addEventListener('click', () => {
    const visible = state.payloadPartitions.filter((p: any) =>
      matchesPartition(p, (state.partitionFilter || '').trim().toLowerCase()),
    );
    const allChecked = visible.length > 0 && visible.every((p: any) => state.selectedPartitions.has(p.name));

    // «Выбрать все» по фильтру выбирает все разделы, а не только видимые:
    // иначе кнопка ведёт себя по-разному в зависимости от поиска.
    for (const p of state.payloadPartitions) {
      if (allChecked) state.selectedPartitions.delete(p.name);
      else state.selectedPartitions.add(p.name);
    }
    renderPartitions();
  });

  els.partitionSearch!.addEventListener('input', () => {
    state.partitionFilter = (els.partitionSearch as HTMLInputElement).value;
    renderPartitions();
  });

  els.btnExtractFiles!.addEventListener('click', () => {
    openExtractDialog();
  });

  els.btnCancelExtract!.addEventListener('click', () => {
    els.modalExtractFiles!.classList.remove('active');
  });

  els.btnConfirmExtract!.addEventListener('click', extractSelectedFiles);

  els.modalExtractFiles!.addEventListener('click', (e) => {
    if (e.target === els.modalExtractFiles) {
      els.modalExtractFiles!.classList.remove('active');
    }
  });

  els.btnExtractSelectAll!.addEventListener('click', () => {
    // Отбор идёт по тому, что сейчас видно: иначе «Deselect all» не
    // снимал бы то, что выбрано в свёрнутых папках.
    const rows = flattenTree(
      sortTree(Array.from(buildFileTree(filteredImageFiles()).values())),
      (state.extractFilter || '').trim() ? new Set<string>() : state.collapsedDirs,
    ).slice(0, FILE_PAGE);

    const allSelected = rows.length > 0 && rows.every((r) => isNodeSelected(r.node));
    for (const { node } of rows) setNodeSelectedState(node, !allSelected);
    renderImageFiles();
  });

  els.extractSearch!.addEventListener('input', () => {
    state.extractFilter = (els.extractSearch as HTMLInputElement).value;
    renderImageFiles();
  });

  els.btnCancelPack!.addEventListener('click', () => {
    packTargets = [];
    closePackFormatMenu(false);
    els.modalPack!.classList.remove('active');
  });

  els.btnConfirmPack!.addEventListener('click', packSection);

  els.modalPack!.addEventListener('click', (e) => {
    if (e.target === els.modalPack) {
      packTargets = [];
      closePackFormatMenu(false);
      els.modalPack!.classList.remove('active');
    }
  });

  // Собственный выпадающий список формата упаковки.
  els.packFormatTrigger?.addEventListener('click', () => {
    if (els.packFormat?.classList.contains('open')) closePackFormatMenu(false);
    else openPackFormatMenu();
  });
  els.packFormatTrigger?.addEventListener('keydown', (e) => {
    const open = !!els.packFormat?.classList.contains('open');
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (!open) openPackFormatMenu();
      else setPackFormatFocus(packFormatOpenOption + (e.key === 'ArrowDown' ? 1 : -1));
      return;
    }
    if (e.key === 'Home' || e.key === 'End') {
      if (!open) return;
      e.preventDefault();
      const count = els.packFormatMenu?.querySelectorAll<HTMLButtonElement>('.custom-select-option').length || 0;
      if (count) setPackFormatFocus(e.key === 'Home' ? 0 : count - 1);
      return;
    }
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      if (!open) {
        openPackFormatMenu();
        return;
      }
      const options = Array.from(els.packFormatMenu?.querySelectorAll<HTMLButtonElement>('.custom-select-option') || []);
      const value = options[packFormatOpenOption]?.dataset.value;
      if (value) selectPackFormat(value);
      return;
    }
    if (e.key === 'Escape') {
      if (!open) return;
      e.preventDefault();
      e.stopPropagation();
      closePackFormatMenu(true);
      return;
    }
    if (e.key === 'Tab') closePackFormatMenu(false);
  });
  els.packFormatMenu?.addEventListener('click', (e) => {
    const option = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.custom-select-option[data-value]');
    if (option?.dataset.value) selectPackFormat(option.dataset.value);
  });
  els.packFormatMenu?.addEventListener('mouseover', (e) => {
    const option = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>('.custom-select-option');
    const menu = els.packFormatMenu;
    if (!option || !menu) return;
    const options = Array.from(menu.querySelectorAll<HTMLButtonElement>('.custom-select-option'));
    const index = options.indexOf(option);
    if (index >= 0 && index !== packFormatOpenOption) setPackFormatFocus(index, false);
  });
  document.addEventListener('pointerdown', (e) => {
    if (!els.packFormat?.classList.contains('open')) return;
    if (e.target instanceof Node && els.packFormat.contains(e.target)) return;
    closePackFormatMenu(false);
  });

  // Сжатие и его уровень доступны только для EROFS.
  (els.packCompressLevel as HTMLInputElement).addEventListener('input', updatePackCompressionUi);
  (els.packCompressLevel as HTMLInputElement).addEventListener('change', triggerPackSliderSpring);

  (els.packOutput as HTMLInputElement).addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      els.btnConfirmPack!.click();
    }
  });

  // ─── Super Pack ────────────────────────────────────────────────────
  els.btnCancelSuperPack!.addEventListener('click', closeSuperPackDialog);
  els.btnConfirmSuperPack!.addEventListener('click', () => {
    void packSuper();
  });
  els.modalSuperPack!.addEventListener('click', (e) => {
    if (e.target === els.modalSuperPack) closeSuperPackDialog();
  });
  els.btnSuperSelectAll!.addEventListener('click', () => {
    const candidates = state.superPack.candidates;
    const selected = state.superPack.selected;
    const allSelected = candidates.length > 0 && candidates.every((c: any) => selected.has(c.name));
    state.superPack.selected = new Set(
      allSelected ? [] : candidates.map((c: any) => c.name),
    );
    renderSuperPartitionCandidates();
  });
  els.superLayout!.addEventListener('change', () => {
    setSuperPackNote('', false);
    updateSuperPackInfoNote();
  });
  els.superGroupPreset!.addEventListener('change', () => {
    updateSuperGroupUi();
    if ((els.superGroupPreset as HTMLSelectElement).value === '__custom__') {
      (els.superGroupCustom as HTMLInputElement).focus();
    }
  });
  els.superSize!.addEventListener('input', updateSuperSizeHint);
  els.superOutput!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !(els.btnConfirmSuperPack as HTMLButtonElement).disabled) {
      els.btnConfirmSuperPack!.click();
    }
  });
  els.superGroupCustom!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !(els.btnConfirmSuperPack as HTMLButtonElement).disabled) {
      els.btnConfirmSuperPack!.click();
    }
  });

  // ─── Super info dumper ─────────────────────────────────────────────
  els.btnSuperInfoClose!.addEventListener('click', closeSuperInfoDialog);
  els.btnSuperInfoCopy!.addEventListener('click', () => {
    void copySuperInfoDump();
  });
  els.btnSuperInfoBrowse!.addEventListener('click', () => {
    void browseSuperInfoFile();
  });
  els.modalSuperInfo!.addEventListener('click', (e) => {
    if (e.target === els.modalSuperInfo) closeSuperInfoDialog();
  });
  els.superInfoImage!.addEventListener('change', () => {
    const value = (els.superInfoImage as HTMLSelectElement).value;
    if (value) void loadSuperInfo(value);
  });

  // ─── Task dock ─────────────────────────────────────────────────────
  els.taskDockTab?.addEventListener('click', () => {
    const dock = els.taskDock!;
    const open = !dock.classList.contains('open');
    dock.classList.toggle('open', open);
    syncTaskDockAria(open);
  });
  els.taskDock?.addEventListener('mouseenter', () => syncTaskDockAria(true));
  els.taskDock?.addEventListener('mouseleave', () => {
    syncTaskDockAria(els.taskDock!.classList.contains('open'));
  });
  els.taskDockClear?.addEventListener('click', (e) => {
    e.stopPropagation();
    // Идущие задачи не трогаем: они ещё обновляют свой прогресс.
    state.tasks = state.tasks.filter((task) => task.status === 'running');
    renderTaskDock();
  });
  els.taskDockList?.addEventListener('click', (e) => {
    const target = e.target as HTMLElement | null;
    const cancelButton = target?.closest<HTMLButtonElement>('[data-task-cancel]');
    if (cancelButton) {
      e.stopPropagation();
      const id = Number(cancelButton.dataset.taskCancel);
      if (Number.isFinite(id)) void cancelKitchenTask(id);
      return;
    }
    const button = target?.closest<HTMLButtonElement>('[data-task-restore]');
    if (!button) return;
    e.stopPropagation();
    const id = Number(button.dataset.taskRestore);
    const task = state.tasks.find((t) => t.id === id);
    if (!task?.restore) return;
    const dock = els.taskDock;
    dock?.classList.remove('open');
    syncTaskDockAria(false);
    try {
      task.restore();
    } catch (err) {
      console.error('Failed to restore task:', err);
    }
  });
  document.addEventListener('pointerdown', (e) => {
    const dock = els.taskDock;
    if (!dock?.classList.contains('open')) return;
    if (!dock.contains(e.target as Node)) {
      dock.classList.remove('open');
      syncTaskDockAria(false);
    }
  });

  // ─── Explorer ───────────────────────────────────────────────────────
  els.explorerSection!.addEventListener('change', () => {
    const key = (els.explorerSection as HTMLSelectElement).value;
    void selectExplorerSource(key);
  });

  els.explorerSearch!.addEventListener('input', () => {
    state.explorerFilter = (els.explorerSearch as HTMLInputElement).value;
    renderExplorerList();
  });

  els.explorerRefresh!.addEventListener('click', () => {
    openExplorerDir(state.explorerPath, true);
  });

  els.explorerUp!.addEventListener('click', openExplorerParent);

  els.explorerBuild!.addEventListener('click', buildApk);
  els.explorerDex!.addEventListener('click', editDexFromExplorer);

  // ─── Explorer: контекстное меню файла ──────────────────────────────
  els.explorerContextHex?.addEventListener('click', () => {
    const pending = pendingExplorerContext;
    hideExplorerContextMenu();
    if (!pending) return;
    if (pending.inArchive) {
      void openHexFile(
        { kind: 'apk', path: pending.archivePath, entry: pending.path },
        pending.name,
        `${pending.archivePath} :: ${pending.path}`,
      );
    } else {
      void openHexFile({ kind: 'disk', path: pending.path }, pending.name, pending.path);
    }
  });
  els.explorerContextMenu?.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      hideExplorerContextMenu();
    }
  });
  document.addEventListener('pointerdown', (e) => {
    if (!els.explorerContextMenu || els.explorerContextMenu.classList.contains('hidden')) return;
    if (!els.explorerContextMenu.contains(e.target as Node)) hideExplorerContextMenu();
  });
  window.addEventListener('blur', hideExplorerContextMenu);
  window.addEventListener('resize', () => {
    hideExplorerContextMenu();
    if (state.hex.open) renderHexWindow();
  });
  els.explorerList?.addEventListener('scroll', hideExplorerContextMenu, { passive: true });

  // ─── Hex editor ────────────────────────────────────────────────────
  els.hexClose!.addEventListener('click', () => void closeHexEditor());
  els.hexSave!.addEventListener('click', () => void saveHexFile());
  els.hexRevert!.addEventListener('click', revertHex);
  els.hexOpen!.addEventListener('click', openHexExternally);
  els.hexGoto!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      hexGotoOffset();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      els.hexViewport!.focus();
    }
  });
  els.hexSearchInput!.addEventListener('input', () => {
    const hex = state.hex;
    hex.search.query = (els.hexSearchInput as HTMLInputElement).value;
    hex.search.matches = [];
    hex.search.current = -1;
    hex.search.searched = false;
    renderHexSearchCount();
  });
  els.hexSearchInput!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      hexSearchStep(e.shiftKey ? -1 : 1);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      els.hexViewport!.focus();
    }
  });
  els.hexSearchMode!.addEventListener('change', () => {
    const hex = state.hex;
    hex.search.mode = (els.hexSearchMode as HTMLSelectElement).value === 'text' ? 'text' : 'hex';
    hex.search.matches = [];
    hex.search.current = -1;
    hex.search.searched = false;
    (els.hexSearchInput as HTMLInputElement).placeholder = hex.search.mode === 'hex'
      ? 'DE AD BE EF'
      : 'Text to find';
    renderHexSearchCount();
  });
  els.hexViewport!.addEventListener('scroll', scheduleHexRender, { passive: true });
  els.hexRows!.addEventListener('mousedown', (e) => {
    if (e.button !== 0) return;
    const hit = hexHitFromEvent(e);
    if (!hit) return;
    e.preventDefault();
    els.hexViewport!.focus();
    hexSelectAt(hit.index, hit.mode, hit.nibble, e.shiftKey);
    hexDragging = true;
  });
  document.addEventListener('mousemove', (e) => {
    if (!hexDragging) return;
    const hex = state.hex;
    if (!hex.open) {
      hexDragging = false;
      return;
    }
    const target = document.elementFromPoint(e.clientX, e.clientY) as HTMLElement | null;
    const byteEl = target?.closest<HTMLElement>('.hex-byte, .hex-char');
    if (!byteEl || !els.hexRows!.contains(byteEl)) return;
    const index = Number(byteEl.dataset.index);
    if (!Number.isFinite(index) || index === hex.cursor) return;
    hex.cursor = index;
    renderHexEditor();
  });
  document.addEventListener('mouseup', () => {
    hexDragging = false;
  });
  els.hexViewport!.addEventListener('keydown', (e) => {
    const hex = state.hex;
    if (!hex.open) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      void closeHexEditor();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault();
      void saveHexFile();
      return;
    }
    if (hex.loading || hex.saving) return;
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === 'z') {
      e.preventDefault();
      hexUndo();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && (e.key.toLowerCase() === 'y' || (e.shiftKey && e.key.toLowerCase() === 'z'))) {
      e.preventDefault();
      hexRedo();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
      e.preventDefault();
      els.hexSearchInput!.focus();
      (els.hexSearchInput as HTMLInputElement).select();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'g') {
      e.preventDefault();
      els.hexGoto!.focus();
      (els.hexGoto as HTMLInputElement).select();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
      e.preventDefault();
      if (hex.bytes.length === 0) return;
      hex.cursor = 0;
      hex.anchor = hex.bytes.length - 1;
      hex.nibble = 0;
      renderHexEditor();
      ensureHexCursorVisible();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && (e.key === 'Home' || e.key === 'End')) {
      e.preventDefault();
      if (hex.bytes.length === 0) return;
      hex.nibble = 0;
      hexMoveCursor(e.key === 'Home' ? 0 : hex.bytes.length - 1, e.shiftKey);
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    const total = hex.bytes.length;
    if (total === 0) return;
    if (e.key === 'Tab') {
      e.preventDefault();
      hex.mode = hex.mode === 'hex' ? 'ascii' : 'hex';
      hex.nibble = 0;
      renderHexEditor();
      return;
    }
    const shift = e.shiftKey;
    const page = Math.max(
      1,
      Math.floor(
        (els.hexViewport!.clientHeight - (els.hexColumns?.offsetHeight || HEX_HEADER_HEIGHT)) / HEX_ROW_HEIGHT,
      ) - 1,
    );
    switch (e.key) {
      case 'ArrowLeft':
        e.preventDefault();
        hex.nibble = 0;
        hexMoveCursor(hex.cursor - 1, shift);
        return;
      case 'ArrowRight':
        e.preventDefault();
        hex.nibble = 0;
        hexMoveCursor(hex.cursor + 1, shift);
        return;
      case 'ArrowUp':
        e.preventDefault();
        hexMoveCursor(hex.cursor - HEX_BYTES_PER_ROW, shift);
        return;
      case 'ArrowDown':
        e.preventDefault();
        hexMoveCursor(hex.cursor + HEX_BYTES_PER_ROW, shift);
        return;
      case 'PageUp':
        e.preventDefault();
        hexMoveCursor(hex.cursor - page * HEX_BYTES_PER_ROW, shift);
        return;
      case 'PageDown':
        e.preventDefault();
        hexMoveCursor(hex.cursor + page * HEX_BYTES_PER_ROW, shift);
        return;
      case 'Home':
        e.preventDefault();
        hex.nibble = 0;
        hexMoveCursor(hex.cursor - (hex.cursor % HEX_BYTES_PER_ROW), shift);
        return;
      case 'End':
        e.preventDefault();
        hex.nibble = 0;
        hexMoveCursor(
          Math.min(total - 1, hex.cursor - (hex.cursor % HEX_BYTES_PER_ROW) + HEX_BYTES_PER_ROW - 1),
          shift,
        );
        return;
      case 'Backspace':
        e.preventDefault();
        hex.nibble = 0;
        hexMoveCursor(hex.cursor - 1, shift);
        return;
    }
    if (hex.mode === 'hex') {
      if (/^[0-9a-fA-F]$/.test(e.key)) {
        e.preventDefault();
        hexTypeHex(e.key.toUpperCase());
      }
    } else if (e.key.length === 1) {
      const code = e.key.charCodeAt(0);
      if (code >= 0x20 && code <= 0x7e) {
        e.preventDefault();
        hexTypeAscii(code);
      }
    }
  });

  // ─── Apk ────────────────────────────────────────────────────────────
  els.btnConfirmApkDex!.addEventListener('click', () => {
    void continuePendingDexOpen();
  });
  els.btnCancelApkDex!.addEventListener('click', cancelPendingDexOpen);
  els.btnApkDexToggle?.addEventListener('click', toggleAllPendingDexes);
  els.btnApkTool!.addEventListener('click', chooseApkTool);

  els.modalApkDex!.addEventListener('click', (e) => {
    if (e.target === els.modalApkDex) {
      cancelPendingDexOpen();
    }
  });

  // ─── Dex editor ────────────────────────────────────────────────────
  els.dexClose!.addEventListener('click', () => void closeDexEditor());
  els.dexLoadingBackground?.addEventListener('click', backgroundDexOperation);
  els.dexLoadingClose!.addEventListener('click', () => void closeDexEditor());
  els.dexSave!.addEventListener('click', () => {
    void saveDexClass();
  });
  els.dexBuild!.addEventListener('click', () => {
    void buildDexApk();
  });
  els.dexModeClasses!.addEventListener('click', () => switchDexSearchMode('classes'));
  els.dexModeNames!.addEventListener('click', () => switchDexSearchMode('names'));
  els.dexSearchCode!.addEventListener('click', () => switchDexSearchMode('code'));

  els.dexClassFilter!.addEventListener('input', () => {
    const input = els.dexClassFilter as HTMLInputElement;
    if (state.dex.search) {
      state.dex.search.query = input.value;
      scheduleDexSearch();
    } else {
      state.dex.filter = input.value;
      renderDexSidebar();
    }
  });

  els.dexClassFilter!.addEventListener('keydown', (e) => {
    const input = els.dexClassFilter as HTMLInputElement;
    if (e.key === 'Enter') {
      if (state.dex.search) {
        e.preventDefault();
        clearDexSearchTimer();
        void runDexSearch();
      } else {
        const needle = state.dex.filter.trim().toLowerCase();
        const classes: any[] = state.dex.dex ? state.dex.classesByDex.get(state.dex.dex) || [] : [];
        const first = classes.find((item: any) => {
          const haystack = `${item.descriptor || ''} ${item.package || ''}.${item.name || ''} ${item.path || ''}`.toLowerCase();
          return !needle || haystack.includes(needle);
        });
        if (first?.path) {
          e.preventDefault();
          void selectDexClass(first.path);
        }
      }
      return;
    }

    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      if (state.dex.search) {
        exitDexSearch();
      } else if (state.dex.filter) {
        state.dex.filter = '';
        input.value = '';
        renderDexSidebar();
      } else {
        input.blur();
      }
    }
  });

  (els.dexMethodJump as HTMLSelectElement).addEventListener('change', () => {
    const value = Number((els.dexMethodJump as HTMLSelectElement).value);
    if (value > 0) jumpDexToLine(value);
  });

  els.dexArea!.addEventListener('input', () => {
    const buffer = currentDexBuffer();
    if (!buffer) return;
    buffer.content = (els.dexArea as HTMLTextAreaElement).value;
    if (state.dex.note) setDexNote('', '');

    if (state.dex.find.open) {
      const anchor = state.dex.find.matches[state.dex.find.current] ?? -1;
      updateDexFind(anchor);
    } else {
      scheduleDexCodeLayer();
    }
    renderDexChrome();
    renderDexTabs();
    syncDexClassRowDirty();
  });

  els.dexArea!.addEventListener('scroll', syncDexHighlightScroll);
  els.dexArea!.addEventListener('keyup', updateDexCaret);
  els.dexArea!.addEventListener('click', updateDexCaret);
  els.dexArea!.addEventListener('select', updateDexCaret);
  els.dexArea!.addEventListener('focus', updateDexCaret);

  els.dexArea!.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault();
      void saveDexClass();
      return;
    }

    if (e.key === 'Escape') {
      e.preventDefault();
      if (state.dex.find.open) closeDexFind();
      else void closeDexEditor();
      return;
    }

    if (e.key === 'Tab' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      e.preventDefault();
      const area = e.target as HTMLTextAreaElement;
      if (area.disabled) return;
      const { selectionStart, selectionEnd, value } = area;
      area.value = `${value.slice(0, selectionStart)}  ${value.slice(selectionEnd)}`;
      area.selectionStart = area.selectionEnd = selectionStart + 2;
      const buffer = currentDexBuffer();
      if (buffer) buffer.content = area.value;
      if (state.dex.find.open) {
        const anchor = state.dex.find.matches[state.dex.find.current] ?? -1;
        updateDexFind(anchor);
      } else {
        renderDexCodeLayer();
      }
      renderDexChrome();
      renderDexTabs();
      syncDexClassRowDirty();
    }
  });

  els.dexFindInput!.addEventListener('input', () => updateDexFind());
  els.dexFindInput!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      gotoDexMatch(e.shiftKey ? -1 : 1);
      return;
    }
    if (e.key === 'Escape') {
      e.preventDefault();
      closeDexFind();
    }
  });
  els.dexFindPrev!.addEventListener('click', () => gotoDexMatch(-1));
  els.dexFindNext!.addEventListener('click', () => gotoDexMatch(1));
  els.dexFindClose!.addEventListener('click', closeDexFind);

  els.editorArea!.addEventListener('input', () => {
    renderEditor();

    // С открытым поиском совпадения надо пересчитать сразу: подсветка
    // в тексте иначе осталась бы от прежней версии файла.
    if (state.find.open) {
      const anchor = state.find.matches[state.find.current] ?? -1;
      updateFind(anchor);
      return;
    }

    scheduleCodeLayer();
  });

  els.editorArea!.addEventListener('scroll', syncHighlightScroll);

  // Каретка ходит и без ввода — стрелками, кликом, Home/End: номер
  // строки и подсветка активной строки должны следовать за ней.
  els.editorArea!.addEventListener('keyup', updateEditorCaret);
  els.editorArea!.addEventListener('click', updateEditorCaret);
  els.editorArea!.addEventListener('select', updateEditorCaret);
  els.editorArea!.addEventListener('focus', updateEditorCaret);

  els.editorArea!.addEventListener('keydown', (e) => {
    // Ctrl/Cmd+S — сохранить, как в любом редакторе.
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault();
      saveEditor();
      return;
    }

    if (e.key === 'Escape') {
      e.preventDefault();
      // Поиск закрывается раньше редактора: иначе закрытие окна
      // редактора спрятало бы панель поиска вместе с собой.
      if (state.find.open) closeFind();
      else void closeEditor();
      return;
    }

    // Tab вставляет отступ, а не уводит фокус: в xml и prop
    // редактируют построчно, и терять место каждый раз неудобно.
    if (e.key === 'Tab' && !e.ctrlKey && !e.metaKey) {
      e.preventDefault();
      const area = e.target as HTMLTextAreaElement;
      const { selectionStart, selectionEnd, value } = area;
      area.value = `${value.slice(0, selectionStart)}  ${value.slice(selectionEnd)}`;
      area.selectionStart = area.selectionEnd = selectionStart + 2;
      renderCodeLayer();
      renderEditor();
    }
  });

  // ─── Поиск по файлу и dex ──────────────────────────────────────────
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && els.taskDock?.classList.contains('open')) {
      els.taskDock.classList.remove('open');
      syncTaskDockAria(false);
    }

    if (els.modalMessage?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeMessageDialog(false);
      }
      return;
    }

    if (els.modalPicker?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closePicker(false);
      }
      return;
    }

    if (els.modalDeleteSection?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeDeleteSectionModal();
      }
      return;
    }

    if (els.modalDeleteProject?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeDeleteProjectModal();
      }
      return;
    }

    if (els.modalApkDex!.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        cancelPendingDexOpen();
      }
      return;
    }

    if (els.modalSuperInfo?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeSuperInfoDialog();
      }
      return;
    }

    if (els.modalSelinuxApplied?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        els.modalSelinuxApplied.classList.remove('active');
      }
      return;
    }

    if (els.modalSelinuxSettings?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeSelinuxSettings();
      }
      return;
    }

    if (els.modalSelinuxFix?.classList.contains('active')) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeSelinuxFixModal();
      }
      return;
    }

    if (state.selinux.open) {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeSelinuxChecker();
      }
      return;
    }

    if (state.hex.open) {
      if (e.defaultPrevented) return;
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        void saveHexFile();
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
        e.preventDefault();
        els.hexSearchInput!.focus();
        (els.hexSearchInput as HTMLInputElement).select();
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        void closeHexEditor();
        return;
      }
      return;
    }

    if (state.dex.open) {
      if (e.defaultPrevented) return;
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        void saveDexClass();
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
        e.preventDefault();
        state.dex.find.open ? closeDexFind() : openDexFind();
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        if (state.dex.find.open) closeDexFind();
        else void closeDexEditor();
        return;
      }
      return;
    }

    if (els.resourcesOverlay!.classList.contains('active')) {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        void saveResources();
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        void closeResources();
      }
      return;
    }

    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
      // Ctrl+F работает из любого поля редактора, иначе пришлось бы
      // нажимать его в textarea, а фокус мог быть уже не там.
      e.preventDefault();
      state.find.open ? closeFind() : openFind();
    }
  });

  els.findInput!.addEventListener('input', () => updateFind());

  els.findInput!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      gotoMatch(e.shiftKey ? -1 : 1);
      return;
    }

    if (e.key === 'Escape') {
      e.preventDefault();
      closeFind();
    }
  });

  els.findNext!.addEventListener('click', () => gotoMatch(1));
  els.findPrev!.addEventListener('click', () => gotoMatch(-1));
  els.findClose!.addEventListener('click', closeFind);

  els.editorSave!.addEventListener('click', saveEditor);
  els.editorRevert!.addEventListener('click', revertEditor);
  els.editorReset?.addEventListener('click', () => void resetEditorXml());
  els.editorClose!.addEventListener('click', () => void closeEditor());

  els.editorOpen!.addEventListener('click', () => {
    if (!state.editor.path) return;
    invoke('open_image', { path: state.editor.path }).catch((err) => alertError(err));
  });

  els.resourcesSearch!.addEventListener('input', () => {
    if (!commitResourceDraft()) {
      (els.resourcesSearch as HTMLInputElement).value = state.resources.filter;
      return;
    }
    state.resources.filter = (els.resourcesSearch as HTMLInputElement).value;
    renderResources();
  });
  els.resourcesValue!.addEventListener('input', () => {
    if (!state.resources.building) els.resourcesState!.textContent = 'Modified';
    (els.resourcesSave as HTMLButtonElement).disabled = state.resources.building;
  });
  els.resourcesEntryName!.addEventListener('input', () => {
    const dirty = resourceEditorDirty();
    if (!state.resources.building) els.resourcesState!.textContent = dirty ? 'Modified' : 'Saved';
    (els.resourcesSave as HTMLButtonElement).disabled = state.resources.building || !dirty || !state.resources.path;
  });
  els.resourcesEntryName!.addEventListener('change', renameSelectedResource);
  els.resourcesEntryName!.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      (els.resourcesEntryName as HTMLInputElement).blur();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      const info = selectedResourceEntry();
      (els.resourcesEntryName as HTMLInputElement).value = info
        ? (info.entry.entry_name || `entry_${info.entry.id}`) : '';
      (els.resourcesEntryName as HTMLInputElement).blur();
    }
  });
  els.resourcesAdd!.addEventListener('click', addResourceEntry);
  els.resourcesDelete!.addEventListener('click', () => void deleteSelectedResource());
  els.resourcesSave!.addEventListener('click', saveResources);
  els.resourcesReset!.addEventListener('click', resetResources);
  els.resourcesBuild!.addEventListener('click', buildResources);
  els.resourcesBackground?.addEventListener('click', backgroundResourcesBuild);
  els.resourcesClose!.addEventListener('click', () => void closeResources());

  // Закрытие окна с несохранённым файлом: onCloseRequested спросил бы
  // пользователя про приложение целиком, а не про конкретный файл.
  window.addEventListener('beforeunload', (e) => {
    if (!editorDirty() && !hexDirty() && !resourceEditorDirty() && !dexEditorDirty()) return;
    e.preventDefault();
    e.returnValue = '';
  });
}

// ─── Своя рамка окна ──────────────────────────────────────────────────
/// Направления, которые Taurу понимает в startResizeDragging. Тип не
/// экспортируется из @tauri-apps/api, поэтому перечисляем сами.
type ResizeDirection =
  | 'East' | 'North' | 'NorthEast' | 'NorthWest'
  | 'South' | 'SouthEast' | 'SouthWest' | 'West';

/// Окно создано без системных декораций, поэтому заголовок рисует
/// приложение, а вместе с ним и изменение размера: GTK/Win32 без рамки
/// не дают тянуть окно за край. Перетаскивание и разворот двойным
/// кликом по titlebar Taurу достаются вместе с атрибутом drag region.
function setupWindowControls() {
  const app = document.getElementById('app');

  if (!app) return;

  // В браузере (npm run dev) рамки окна нет вовсе — прячем свою.
  if (!isTauri) {
    app.classList.add('no-titlebar');
    return;
  }

  const appWindow = getCurrentWindow();

  document.getElementById('win-minimize')?.addEventListener('click', () => {
    void appWindow.minimize();
  });
  document.getElementById('win-maximize')?.addEventListener('click', () => {
    void appWindow.toggleMaximize();
  });
  document.getElementById('win-close')?.addEventListener('click', () => {
    void appWindow.close();
  });

  // В maximized иконка кнопки должна показывать «свернуть обратно», а зоны
  // для мыши на краях — исчезнуть, иначе окно не отлипнет от краёв экрана.
  const syncMaximized = async () => {
    app.classList.toggle('maximized', await appWindow.isMaximized());
  };
  void syncMaximized();
  void appWindow.onResized(() => void syncMaximized());

  document.querySelectorAll<HTMLElement>('[data-resize]').forEach((handle) => {
    handle.addEventListener('mousedown', (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      void appWindow.startResizeDragging(handle.dataset.resize as ResizeDirection);
    });
  });
}

// ─── Init ─────────────────────────────────────────────────────────────
async function init() {
  setupWindowControls();
  setupEventListeners();
  setupSettings();
  renderTaskDock();
  switchView('projects');
  await loadProjects();
  renderExplorer();
  await loadKitchenPath();
  updateStorageLabel('');

  if (isTauri) {
    await tauriListen<{
      percent: number;
      overallPercent?: number;
      partitionName: string;
      status: string;
      taskId?: number;
      error?: string;
    }>(
      'payload-progress',
      (event) => {
        const payload = event.payload;
        const percent = typeof payload?.percent === 'number' ? payload.percent : null;
        const overall = typeof payload?.overallPercent === 'number'
          ? payload.overallPercent
          : percent;
        if (overall !== null) {
          setProgress(overall);
        }

        const status = payload?.status || '';
        const partition = payload?.partitionName || '';
        const taskId = typeof payload?.taskId === 'number' ? payload.taskId : null;

        if (status === 'extracting') {
          const current = typeof payload?.current === 'number' ? payload.current : null;
          const total = typeof payload?.total === 'number' ? payload.total : null;
          const detail = partition ? `Extracting ${partition}` : 'Extracting partitions';
          const operationCount = current !== null && total !== null && total > 0
            ? ` · ${current}/${total} operations`
            : '';
          setProgressLabel(`${detail}${operationCount}`);
        }

        if (status === 'done') {
          if (taskId !== null) finishKitchenTask(taskId);
          return;
        }
        if (status === 'cancelled') {
          if (taskId !== null) markKitchenTaskCancelled(taskId);
          return;
        }
        if (status === 'error') {
          if (taskId !== null) {
            failKitchenTask(
              taskId,
              payload?.error || `Failed to extract ${partition}.img`,
            );
          }
          return;
        }
        if (status === 'extracting') {
          updateTaskFromEvent(
            'payload',
            partition ? 'Extracting' : 'Extracting partitions',
            percent,
            taskId,
          );
        }
      },
    );

    await tauriListen<{ stage: string; percent: number; taskId?: number }>(
      'apk-progress',
      (event) => {
        updateTaskFromEvent(
          'apk',
          event.payload?.stage || '',
          typeof event.payload?.percent === 'number' ? event.payload.percent : null,
          event.payload?.taskId ?? null,
        );
        if (state.apkProgressActive) {
          if (typeof event.payload?.percent === 'number') {
            setProgress(event.payload.percent);
          }
          if (event.payload?.stage) {
            setProgressLabel(event.payload.stage);
          }
        }

        if (
          state.resources.building
          && state.resources.path
          && typeof event.payload?.taskId === 'number'
          && event.payload.taskId === state.resources.activeTaskId
        ) {
          const stage = event.payload?.stage;
          const percent = event.payload?.percent;
          if (typeof percent === 'number') {
            const next = Math.max(
              state.resources.progress ?? 0,
              Math.max(0, Math.min(100, percent)),
            );
            state.resources.progress = next;
          }
          if (stage) {
            state.resources.note = state.resources.progress === null
              ? stage
              : `${stage} · ${Math.round(state.resources.progress)}%`;
            state.resources.noteError = false;
          }
          renderResourceChrome();
        }

        if (!state.dex.open || (!state.dex.loading && !state.dex.building)) return;
        if (typeof event.payload?.taskId !== 'number' || event.payload.taskId !== state.dex.activeTaskId) return;
        const stage = event.payload?.stage;
        const percent = event.payload?.percent;
        if (!stage) return;
        if (typeof percent === 'number') {
          const next = Math.max(
            state.dex.progress ?? 0,
            Math.max(0, Math.min(100, percent)),
          );
          state.dex.progress = next;
          state.dex.loadingDesc = `${stage} · ${Math.round(next)}%`;
        } else {
          state.dex.loadingDesc = stage;
        }
        renderDexLoading();
      },
    );

    await tauriListen<{ stage: string; percent: number; taskId?: number }>(
      'pack-progress',
      (event) => {
        updateTaskFromEvent(
          'pack',
          event.payload?.stage || '',
          typeof event.payload?.percent === 'number' ? event.payload.percent : null,
          event.payload?.taskId ?? null,
        );
        if (typeof event.payload?.percent === 'number') {
          setProgress(event.payload.percent);
        }
        if (event.payload?.stage) {
          setProgressLabel(event.payload.stage);
        }
      },
    );

    await tauriListen<{ stage: string; percent: number; taskId?: number }>(
      'super-progress',
      (event) => {
        updateTaskFromEvent(
          'super',
          event.payload?.stage || '',
          typeof event.payload?.percent === 'number' ? event.payload.percent : null,
          event.payload?.taskId ?? null,
        );
        if (typeof event.payload?.percent === 'number') {
          setProgress(event.payload.percent);
        }
        if (event.payload?.stage) {
          setProgressLabel(event.payload.stage);
        }
      },
    );

    await tauriListen<{ stage: string; message: string; percent: number; taskId?: number }>(
      'selinux-progress',
      (event) => {
        const payload = event.payload;
        updateTaskFromEvent(
          'selinux',
          payload?.message || payload?.stage || '',
          typeof payload?.percent === 'number' ? payload.percent : null,
          payload?.taskId ?? null,
        );
        if (!state.selinux.checking) return;
        if (typeof payload?.percent === 'number') {
          state.selinux.progress = Math.max(0, Math.min(100, payload.percent));
        }
        if (payload?.message) state.selinux.progressStage = payload.message;
        else if (payload?.stage) state.selinux.progressStage = payload.stage;
        renderSelinuxProgress();
        renderSelinuxStatus();
      },
    );
  }
}

init();
