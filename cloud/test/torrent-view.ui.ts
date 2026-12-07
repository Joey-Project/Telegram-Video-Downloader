import { describe, expect, it, vi } from "vitest";
import { createTorrentView, TORRENT_DRAFT_STORAGE_KEY } from "../public/file/torrent-view.js";
import type { TorrentOperation } from "../public/file/torrent-view.js";
import { validateTorrentActionPayload } from "../src/torrent_actions";

const HASH = "a".repeat(40);
const TASK_ID = "task-owner-1";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() { return values.size; },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => values.delete(key),
    setItem: (key, value) => values.set(key, String(value)),
  };
}

interface SentAction {
  payload: Record<string, unknown>;
  requestId: string;
}

function sentAt(actions: SentAction[], index = 0): SentAction {
  const action = actions.at(index);
  if (!action) throw new Error(`Expected action at index ${index}.`);
  return action;
}

function actionOperation(requestId: string, seq: number, result: Record<string, unknown>, status = "completed"): TorrentOperation {
  return { seq, kind: "torrent_action", request_id: requestId, status, result };
}

function detailResult({
  page = 0,
  folderId = 0,
  inventoryRevision = 1,
  selectionRevision = 1,
  selectedIndexes = [],
  taskId = TASK_ID,
  taskName = "Example torrent",
  filter = "music",
  entries,
  scopeIndexes = [0, 1, 2],
  hasMore = false,
}: {
  page?: number;
  folderId?: number;
  inventoryRevision?: number;
  selectionRevision?: number;
  selectedIndexes?: number[];
  taskId?: string;
  taskName?: string;
  filter?: string;
  entries?: Array<Record<string, unknown>>;
  scopeIndexes?: number[];
  hasMore?: boolean;
} = {}) {
  return {
    operation: "detail",
    task: {
      task_id: taskId,
      name: taskName,
      phase: "downloading",
      state: "downloading",
      progress: 0.42,
      inventory_revision: inventoryRevision,
      selection_revision: selectionRevision,
      selected_indexes: selectedIndexes,
      selected_count: selectedIndexes.length,
      import_count: 0,
      error: "",
    },
    page,
    page_size: 50,
    total: 51,
    has_more: hasMore,
    folder_id: folderId,
    query: "",
    filter,
    scope_indexes: scopeIndexes,
    entries: entries ?? [{
      kind: "folder", id: 1, path: "Album", indexes: [0, 1],
    }, {
      kind: "file", index: 2, path: "Album/Disc 1/01.flac", size: 4096,
      progress: 0.25, complete: false, selected: false, supported_music: true,
      needs_reconfirm: false, music_stage: "waiting_for_download",
    }],
  };
}

function reviewResult(indexes: number[], taskId = TASK_ID) {
  return {
    operation: "review",
    review_id: "review-owner-1",
    task_id: taskId,
    inventory_revision: 1,
    selection_revision: 1,
    selected_indexes: indexes,
    selected_count: indexes.length,
    total_bytes: indexes.length * 4096,
    ready_count: 0,
    waiting_count: indexes.length,
    existing_import_count: 0,
    removed_pending_count: 0,
    entries: indexes.slice(0, 50).map((index) => ({
      kind: "file", index, path: `Album/${index}.flac`, size: 4096, progress: 0.25,
      complete: false, selected: true, supported_music: true, needs_reconfirm: false,
      music_stage: "waiting_for_download",
    })),
    more_count: Math.max(0, indexes.length - 50),
  };
}

function mount() {
  document.body.innerHTML = "<main><div id='torrent-root'></div></main>";
  const root = document.querySelector<HTMLElement>("#torrent-root")!;
  const submit = vi.fn(async (_payload: Record<string, unknown>, _requestId: string) => true);
  const storage = memoryStorage();
  const taskRoutes: Array<[string, string]> = [];
  let operations: TorrentOperation[] = [];
  const view = createTorrentView({
    root, submit, storage,
    onTaskOpen: (taskRef, type) => taskRoutes.push([type, taskRef]),
  });
  const sent = (): SentAction[] => submit.mock.calls.map(([payload, requestId]) => ({ payload, requestId }));
  const publish = (requestId: string, seq: number, result: Record<string, unknown>, extra: Pick<TorrentOperation, "details_incomplete" | "result_truncated"> = {}) => {
    operations = [...operations, { ...actionOperation(requestId, seq, result), ...extra }];
    view.setSnapshot({
      operations,
      pending_requests: [],
    });
  };
  const republish = () => view.setSnapshot({ operations, pending_requests: [] });
  const settle = async () => { await Promise.resolve(); await Promise.resolve(); };
  return { root, submit, storage, taskRoutes, view, sent, publish, republish, settle };
}

describe("torrent selection Mini App", () => {
  it("opens a hash deep link supplied by the app shell", async () => {
    const ui = mount();
    ui.view.open("", HASH);
    await ui.settle();

    expect(ui.taskRoutes).toEqual([["hash", HASH]]);
    expect(sentAt(ui.sent()).payload).toEqual({
      operation: "detail", hash: HASH, page: 0, folder_id: 0, query: "", filter: "music",
    });
    expect(() => validateTorrentActionPayload(sentAt(ui.sent()).payload)).not.toThrow();
    ui.view.dispose();
  });

  it("opens catalog after the owner gate, navigates by hash, and keeps drafts across pages and search", async () => {
    const ui = mount();
    expect(ui.submit).not.toHaveBeenCalled();
    ui.view.open();
    await ui.settle();
    const catalogRequest = sentAt(ui.sent());
    expect(catalogRequest.payload).toEqual({ operation: "catalog", page: 0, query: "" });
    expect(() => validateTorrentActionPayload(catalogRequest.payload)).not.toThrow();
    ui.publish(catalogRequest.requestId, 10, {
      operation: "catalog", page: 0, page_size: 50, total: 1, has_more: false,
      query: "", rows: [{ hash: HASH, name: "Example torrent", state: "downloading", progress: 0.42, size: 8192 }],
    });
    expect(ui.root.textContent).toContain("Example torrent");
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-open]")!.click();
    await ui.settle();
    expect(ui.taskRoutes).toEqual([["hash", HASH]]);
    const detailRequest = ui.sent().at(-1)!;
    expect(detailRequest.payload).toEqual({
      operation: "detail", hash: HASH, page: 0, folder_id: 0, query: "", filter: "music",
    });
    expect(() => validateTorrentActionPayload(detailRequest.payload)).not.toThrow();
    ui.publish(detailRequest.requestId, 11, detailResult({ hasMore: true }));
    expect(ui.root.textContent).toContain("Downloading · 42.0%");
    expect(ui.root.textContent).not.toContain("Inventory r1");
    expect(ui.root.textContent).not.toMatch(/Folder \d+/u);
    expect(ui.root.textContent).toContain("Task root");
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-select-scope]")!.click();
    expect(ui.root.textContent).toContain("3 selected");
    const stored = JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}");
    expect(stored[TASK_ID].indexes).toEqual([0, 1, 2]);

    ui.root.querySelector<HTMLButtonElement>('[data-torrent-detail-page="1"]')!.click();
    await ui.settle();
    const secondPageRequest = ui.sent().at(-1)!;
    expect(secondPageRequest.payload).toMatchObject({ operation: "detail", hash: HASH, page: 1 });
    ui.publish(secondPageRequest.requestId, 12, detailResult({
      page: 1, entries: [{ kind: "file", index: 50, path: "Bonus/hidden.flac", size: 8192,
        progress: 1, complete: true, selected: false, supported_music: true, needs_reconfirm: false, music_stage: "ready" }],
      scopeIndexes: [50],
    }));
    expect(ui.root.textContent).toContain("3 selected");
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="50"]')).not.toBeNull();

    const search = ui.root.querySelector<HTMLInputElement>('[data-torrent-detail-search] input[name="query"]')!;
    search.value = "bonus";
    ui.root.querySelector<HTMLFormElement>("[data-torrent-detail-search]")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await ui.settle();
    const searchRequest = ui.sent().at(-1)!;
    expect(searchRequest.payload).toMatchObject({ operation: "detail", query: "bonus", page: 0, hash: HASH });
    expect(() => validateTorrentActionPayload(searchRequest.payload)).not.toThrow();
    ui.publish(searchRequest.requestId, 13, detailResult({ page: 0, entries: [] }));
    expect(ui.root.textContent).toContain("3 selected");
    expect(ui.submit).toHaveBeenCalledTimes(4);
    ui.view.dispose();
  });

  it.each(["while the POST is pending", "after the POST is accepted"])(
    "keeps late detail results scoped to the task selected after navigation %s",
    async (submitTiming) => {
    const ui = mount();
    const hashA = "a".repeat(40);
    const hashB = "b".repeat(40);
    ui.view.open();
    await ui.settle();
    const catalog = sentAt(ui.sent());
    ui.publish(catalog.requestId, 10, {
      operation: "catalog", page: 0, page_size: 50, total: 2, has_more: false, query: "",
      rows: [
        { hash: hashA, name: "Task A", state: "downloading", progress: 0.25, size: 4096 },
        { hash: hashB, name: "Task B", state: "downloading", progress: 0.75, size: 8192 },
      ],
    });

    let finishTaskASubmit!: (queued: boolean) => void;
    if (submitTiming === "while the POST is pending") {
      ui.submit.mockImplementationOnce(() => new Promise<boolean>((resolve) => { finishTaskASubmit = resolve; }));
    }
    ui.root.querySelector<HTMLButtonElement>(`[data-torrent-open="${hashA}"]`)!.click();
    const detailA = sentAt(ui.sent(), 1);
    expect(detailA.payload).toMatchObject({ operation: "detail", hash: hashA });
    if (submitTiming === "after the POST is accepted") await ui.settle();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-back]")!.click();
    expect(ui.root.querySelector<HTMLButtonElement>(`[data-torrent-open="${hashB}"]`)?.disabled).toBe(false);
    expect(ui.root.querySelector<HTMLButtonElement>(`[data-torrent-control][data-torrent-hash="${hashB}"]`)?.disabled)
      .toBe(submitTiming === "while the POST is pending");
    ui.root.querySelector<HTMLButtonElement>(`[data-torrent-open="${hashB}"]`)!.click();
    await ui.settle();
    expect(ui.view.currentTaskId()).toBe(hashB);
    expect(ui.root.querySelector("h2")?.textContent).toBe("Task B");
    if (submitTiming === "while the POST is pending") {
      expect(ui.sent()).toHaveLength(2);
      expect(ui.root.textContent).toContain("Waiting for the previous request to finish");
      finishTaskASubmit(true);
      await ui.settle();
    }
    expect(ui.sent()).toHaveLength(3);
    const detailB = sentAt(ui.sent(), 2);
    expect(detailB.payload).toMatchObject({ operation: "detail", hash: hashB });

    ui.publish(detailA.requestId, 11, {
      ...detailResult({ entries: [{ kind: "file", index: 3, path: "Task A/old-track.flac", size: 4096,
        progress: 1, complete: true, selected: true, supported_music: true,
        needs_reconfirm: false, music_stage: "ready" }], scopeIndexes: [3] }),
      task: { ...detailResult().task, task_id: "task-A", name: "Task A", selected_indexes: [3], selected_count: 1 },
    });
    expect(ui.root.textContent).not.toContain("Task A/old-track.flac");
    expect(ui.root.querySelector('[data-torrent-file="3"]')).toBeNull();
    expect(ui.root.textContent).toContain("Waiting for task files");
    expect(ui.root.querySelector("h2")?.textContent).toBe("Task B");

    ui.publish(detailB.requestId, 12, {
      ...detailResult({ entries: [{ kind: "file", index: 4, path: "Task B/current-track.flac", size: 8192,
        progress: 1, complete: true, selected: true, supported_music: true,
        needs_reconfirm: false, music_stage: "ready" }], scopeIndexes: [4] }),
      task: { ...detailResult().task, task_id: "task-B", name: "Task B", selected_indexes: [4], selected_count: 1 },
    });
    expect(ui.root.textContent).toContain("Task B");
    expect(ui.root.textContent).toContain("Task B/current-track.flac");
    expect(ui.root.textContent).not.toContain("Task A/old-track.flac");
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="4"]')?.checked).toBe(true);
    const savedDrafts = JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}");
    expect(savedDrafts["task-B"].indexes).toEqual([4]);
    expect(savedDrafts["task-A"]).toBeUndefined();

    ui.publish(detailA.requestId, 11, {
      ...detailResult({ entries: [{ kind: "file", index: 3, path: "Task A/old-track.flac", size: 4096,
        progress: 1, complete: true, selected: true, supported_music: true,
        needs_reconfirm: false, music_stage: "ready" }], scopeIndexes: [3] }),
      task: { ...detailResult().task, task_id: "task-A", name: "Task A", selected_indexes: [3], selected_count: 1 },
    });
    expect(ui.root.textContent).toContain("Task B/current-track.flac");
    expect(ui.root.textContent).not.toContain("Task A/old-track.flac");
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="4"]')?.checked).toBe(true);
    expect(JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}")["task-B"].indexes).toEqual([4]);
    ui.view.dispose();
  });

  it("cancels read-only review without confirming, then confirms only the exact saved review", async () => {
    const ui = mount();
    ui.view.open(TASK_ID);
    await ui.settle();
    const detailRequest = sentAt(ui.sent());
    expect(detailRequest.payload).toMatchObject({ operation: "detail", task_id: TASK_ID });
    expect(() => validateTorrentActionPayload(detailRequest.payload)).not.toThrow();
    ui.publish(detailRequest.requestId, 20, detailResult());
    ui.root.querySelector<HTMLButtonElement>('[data-torrent-file="2"]')!.click();
    await ui.settle();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const reviewRequest = ui.sent().at(-1)!;
    expect(reviewRequest.payload).toEqual({
      operation: "review", task_id: TASK_ID, inventory_revision: 1, selection_revision: 1,
      selected_indexes: [2],
    });
    expect(() => validateTorrentActionPayload(reviewRequest.payload)).not.toThrow();
    ui.publish(reviewRequest.requestId, 21, reviewResult([2]));
    expect(ui.root.textContent).toContain("READ-ONLY REVIEW");
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review-cancel]")!.click();
    expect(ui.root.textContent).not.toContain("READ-ONLY REVIEW");
    expect(ui.root.textContent).toContain("1 selected");
    expect(ui.sent().some(({ payload }) => payload.operation === "confirm")).toBe(false);

    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const secondReview = ui.sent().at(-1)!;
    ui.publish(secondReview.requestId, 22, reviewResult([2]));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")!.click();
    await ui.settle();
    const confirm = ui.sent().at(-1)!;
    expect(confirm.payload).toEqual({ operation: "confirm", review_seq: 22, review_id: "review-owner-1" });
    expect(() => validateTorrentActionPayload(confirm.payload)).not.toThrow();
    expect(ui.sent().some(({ payload }) => payload.operation === "review" && "selected_indexes" in payload)).toBe(true);
    ui.view.dispose();
  });

  it("settles a late Task A confirmation without clearing Task B state", async () => {
    const ui = mount();
    const hashB = "b".repeat(40);
    ui.view.open("task-A");
    await ui.settle();
    const detailA = sentAt(ui.sent());
    ui.publish(detailA.requestId, 50, detailResult({
      taskId: "task-A", taskName: "Task A", scopeIndexes: [2],
    }));
    ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const reviewA = sentAt(ui.sent(), 1);
    ui.publish(reviewA.requestId, 51, reviewResult([2], "task-A"));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")!.click();
    await ui.settle();
    const confirmA = sentAt(ui.sent(), 2);
    expect(confirmA.payload).toEqual({ operation: "confirm", review_seq: 51, review_id: "review-owner-1" });

    ui.root.querySelector<HTMLButtonElement>("[data-torrent-back]")!.click();
    const catalog = sentAt(ui.sent(), 3);
    ui.publish(catalog.requestId, 52, {
      operation: "catalog", page: 0, page_size: 50, total: 1, has_more: false, query: "",
      rows: [{ hash: hashB, name: "Task B", state: "downloading", progress: 0.75, size: 8192 }],
    });
    await ui.settle();
    ui.root.querySelector<HTMLButtonElement>(`[data-torrent-open="${hashB}"]`)!.click();
    const detailB = sentAt(ui.sent(), 4);
    await ui.settle();
    ui.publish(detailB.requestId, 53, detailResult({
      taskId: "task-B", taskName: "Task B", entries: [{ kind: "file", index: 4,
        path: "Task B/current-track.flac", size: 8192, progress: 1, complete: true,
        selected: false, supported_music: true, needs_reconfirm: false, music_stage: "ready" }],
      scopeIndexes: [4],
    }));
    ui.root.querySelector<HTMLInputElement>('[data-torrent-file="4"]')!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const reviewB = sentAt(ui.sent(), 5);
    ui.publish(reviewB.requestId, 54, reviewResult([4], "task-B"));
    expect(ui.root.textContent).toContain("READ-ONLY REVIEW");
    expect(ui.root.textContent).toContain("Task B/current-track.flac");
    expect(ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")?.disabled).toBe(true);

    ui.publish(confirmA.requestId, 55, { operation: "confirm", confirmed: true, task_id: "task-A" });
    expect(ui.sent()).toHaveLength(6);
    expect(ui.root.textContent).toContain("Task B/current-track.flac");
    expect(ui.root.textContent).toContain("READ-ONLY REVIEW");
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="4"]')?.checked).toBe(true);
    expect(ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")?.disabled).toBe(false);
    const savedDrafts = JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}");
    expect(savedDrafts["task-A"]).toBeUndefined();
    expect(savedDrafts["task-B"].indexes).toEqual([4]);
    ui.view.dispose();
  });

  it("locks only the confirming task draft until its confirmation receipt settles", async () => {
    const ui = mount();
    ui.view.open("task-A");
    await ui.settle();
    const detailA = sentAt(ui.sent());
    ui.publish(detailA.requestId, 70, detailResult({
      taskId: "task-A", taskName: "Task A", scopeIndexes: [2],
    }));
    ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const reviewA = sentAt(ui.sent(), 1);
    ui.publish(reviewA.requestId, 71, reviewResult([2], "task-A"));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")!.click();
    await ui.settle();
    const confirmA = sentAt(ui.sent(), 2);

    const file = ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')!;
    expect(file.disabled).toBe(true);
    file.checked = false;
    file.dispatchEvent(new Event("change", { bubbles: true }));
    const folder = ui.root.querySelector<HTMLInputElement>('[data-torrent-folder-select="1"]')!;
    expect(folder.disabled).toBe(true);
    folder.checked = true;
    folder.dispatchEvent(new Event("change", { bubbles: true }));
    const selectScope = ui.root.querySelector<HTMLButtonElement>("[data-torrent-select-scope]")!;
    const clearScope = ui.root.querySelector<HTMLButtonElement>("[data-torrent-clear-scope]")!;
    expect(selectScope.disabled).toBe(true);
    expect(clearScope.disabled).toBe(true);
    selectScope.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    clearScope.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    expect(JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}")["task-A"].indexes).toEqual([2]);

    ui.root.querySelector<HTMLButtonElement>("[data-torrent-detail-refresh]")!.click();
    await ui.settle();
    const changedDetail = sentAt(ui.sent(), 3);
    ui.publish(changedDetail.requestId, 72, detailResult({
      taskId: "task-A", taskName: "Task A", inventoryRevision: 2, selectionRevision: 2,
      selectedIndexes: [0], scopeIndexes: [0],
    }));
    const rebase = ui.root.querySelector<HTMLButtonElement>("[data-torrent-rebase]")!;
    expect(rebase.disabled).toBe(true);
    rebase.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    const draft = JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}")["task-A"];
    expect(draft).toEqual({ inventoryRevision: 1, selectionRevision: 1, indexes: [2] });
    expect(confirmA.payload).toEqual({ operation: "confirm", review_seq: 71, review_id: "review-owner-1" });
    ui.view.dispose();
  });

  it("rejects a confirmation result for a different task without deleting the reviewed draft", async () => {
    const ui = mount();
    ui.view.open("task-A");
    await ui.settle();
    const detail = sentAt(ui.sent());
    ui.publish(detail.requestId, 60, detailResult({ taskId: "task-A", taskName: "Task A", scopeIndexes: [2] }));
    ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const review = sentAt(ui.sent(), 1);
    ui.publish(review.requestId, 61, reviewResult([2], "task-A"));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-confirm]")!.click();
    await ui.settle();
    const confirm = sentAt(ui.sent(), 2);

    ui.publish(confirm.requestId, 62, { operation: "confirm", confirmed: true, task_id: "task-B" });
    expect(ui.root.textContent).toContain("did not match the reviewed task");
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')?.checked).toBe(true);
    expect(ui.root.querySelector<HTMLInputElement>('[data-torrent-file="2"]')?.disabled).toBe(true);
    expect(ui.root.querySelector("[data-torrent-confirm]")).toBeNull();
    expect(JSON.parse(ui.storage.getItem(TORRENT_DRAFT_STORAGE_KEY) ?? "{}")["task-A"].indexes).toEqual([2]);
    ui.view.dispose();
  });

  it("rejects same-sequence results carrying another request ID", async () => {
    const detailUi = mount();
    detailUi.view.open(TASK_ID);
    await detailUi.settle();
    const detail = sentAt(detailUi.sent());
    detailUi.view.setSnapshot({
      operations: [actionOperation("previous-epoch-detail", 24, detailResult({
        entries: [{ kind: "file", index: 98, path: "FORGED DETAIL RESULT.flac", size: 4096,
          progress: 1, complete: true, selected: false, supported_music: true,
          needs_reconfirm: false, music_stage: "ready" }],
        scopeIndexes: [98],
      }))],
      pending_requests: [],
    });
    detailUi.view.recordReceipt(detail.requestId, { seq: 24 });
    expect(detailUi.root.textContent).toContain("belongs to a different request");
    expect(detailUi.root.textContent).not.toContain("FORGED DETAIL RESULT.flac");
    expect(detailUi.root.querySelector('[data-torrent-file="98"]')).toBeNull();
    detailUi.view.dispose();

    const reviewUi = mount();
    reviewUi.view.open(TASK_ID);
    await reviewUi.settle();
    const validDetail = sentAt(reviewUi.sent());
    reviewUi.publish(validDetail.requestId, 30, detailResult());
    reviewUi.root.querySelector<HTMLButtonElement>('[data-torrent-file="2"]')!.click();
    reviewUi.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await reviewUi.settle();
    const review = sentAt(reviewUi.sent(), 1);
    const forgedReview = {
      ...reviewResult([2]),
      entries: [{ kind: "file", index: 2, path: "FORGED REVIEW RESULT.flac", size: 4096,
        progress: 1, complete: true, selected: true, supported_music: true,
        needs_reconfirm: false, music_stage: "ready" }],
    };
    reviewUi.view.setSnapshot({
      operations: [
        actionOperation(validDetail.requestId, 30, detailResult()),
        actionOperation("previous-epoch-review", 31, forgedReview),
      ],
      pending_requests: [],
    });
    reviewUi.view.recordReceipt(review.requestId, { seq: 31 });
    expect(reviewUi.root.textContent).toContain("belongs to a different request");
    expect(reviewUi.root.textContent).not.toContain("FORGED REVIEW RESULT.flac");
    expect(reviewUi.root.querySelector("[data-torrent-confirm]")).toBeNull();
    expect(reviewUi.sent().some(({ payload }) => payload.operation === "confirm")).toBe(false);
    reviewUi.view.dispose();

    const legacyUi = mount();
    legacyUi.view.open(TASK_ID);
    await legacyUi.settle();
    const legacyDetail = sentAt(legacyUi.sent());
    legacyUi.view.recordReceipt(legacyDetail.requestId, { seq: 40 });
    const legacyOperation: TorrentOperation = {
      seq: 40, kind: "torrent_action", status: "completed", result: detailResult(),
    };
    legacyUi.view.setSnapshot({ operations: [legacyOperation], pending_requests: [] });
    expect(legacyUi.root.textContent).toContain("Album/Disc 1/01.flac");
    expect(legacyUi.root.textContent).not.toContain("belongs to a different request");
    legacyUi.view.dispose();
  });

  it("allows an explicit empty review to clear saved selections and rejects stale drafts visibly", async () => {
    const ui = mount();
    ui.view.open(TASK_ID);
    await ui.settle();
    const detail = sentAt(ui.sent());
    ui.publish(detail.requestId, 30, detailResult({ selectedIndexes: [0, 1] }));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-clear-scope]")!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.click();
    await ui.settle();
    const review = ui.sent().at(-1)!;
    expect(review.payload).toMatchObject({ operation: "review", selected_indexes: [] });
    expect(() => validateTorrentActionPayload(review.payload)).not.toThrow();

    ui.publish(review.requestId, 31, reviewResult([]));
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-review-cancel]")!.click();
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-detail-refresh]")!.click();
    await ui.settle();
    const refreshed = ui.sent().at(-1)!;
    ui.publish(refreshed.requestId, 32, detailResult({ inventoryRevision: 2, selectionRevision: 2, selectedIndexes: [0] }));
    expect(ui.root.textContent).toContain("Task files or saved selection changed");
    expect(ui.root.querySelector<HTMLButtonElement>("[data-torrent-review]")!.disabled).toBe(true);
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-rebase]")!.click();
    expect(ui.root.textContent).not.toContain("Task files or saved selection changed");
    expect(ui.root.textContent).toContain("1 selected");
    ui.view.dispose();
  });

  it("offers indexed subtitle actions for completed video files and requires an explicit search result choice", async () => {
    const ui = mount();
    ui.view.open(TASK_ID);
    await ui.settle();
    const musicDetail = sentAt(ui.sent());
    ui.publish(musicDetail.requestId, 40, detailResult());
    expect(ui.root.querySelector("[data-torrent-show-all-files]")).not.toBeNull();
    expect(ui.root.textContent).toContain("Show all files, including videos");

    ui.root.querySelector<HTMLButtonElement>("[data-torrent-show-all-files]")!.click();
    await ui.settle();
    const allFiles = ui.sent().at(-1)!;
    expect(allFiles.payload).toMatchObject({ operation: "detail", filter: "all" });
    ui.publish(allFiles.requestId, 41, detailResult({
      filter: "all",
      entries: [
        { kind: "file", index: 10, path: "Series/Show S01E01.mkv", size: 8192,
          progress: 1, complete: true, is_video: true, selected: false, supported_music: false,
          needs_reconfirm: false, music_stage: null },
        { kind: "file", index: 11, path: "Series/Show S01E02.mkv", size: 8192,
          progress: 0.5, complete: false, is_video: true, selected: false, supported_music: false,
          needs_reconfirm: false, music_stage: null },
        { kind: "file", index: 12, path: "Series/Show S01E01.nfo", size: 256,
          progress: 1, complete: true, is_video: false, selected: false, supported_music: false,
          needs_reconfirm: false, music_stage: null },
      ],
    }));
    expect(ui.root.querySelectorAll("[data-torrent-subtitles]")).toHaveLength(1);
    expect(ui.root.querySelector('[data-torrent-subtitles="10"]')).not.toBeNull();
    expect(ui.root.querySelector('[data-torrent-subtitles="11"]')).toBeNull();
    expect(ui.root.querySelector('[data-torrent-subtitles="12"]')).toBeNull();

    ui.root.querySelector<HTMLButtonElement>('[data-torrent-subtitles="10"]')!.click();
    expect(ui.root.textContent).toContain("Upload via Telegram");
    expect(ui.root.textContent).toContain(".srt or .ass");
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-subtitle-upload]")!.click();
    await ui.settle();
    const upload = ui.sent().at(-1)!;
    expect(upload.payload).toEqual({ operation: "subtitle_upload", task_id: TASK_ID,
      inventory_revision: 1, file_index: 10 });
    expect(() => validateTorrentActionPayload(upload.payload)).not.toThrow();
    ui.publish(upload.requestId, 42, {
      operation: "subtitle_upload", subtitle_action: "upload", status: "waiting_for_file",
    });
    expect(ui.root.textContent).toContain("Reply with a .srt or .ass file");
    expect(ui.root.textContent).toContain("choose No language");

    const query = ui.root.querySelector<HTMLInputElement>('[data-torrent-subtitle-search] input[name="query"]')!;
    query.value = "Show S01E01";
    Reflect.set(ui.root.querySelector('[data-torrent-subtitle-search] select[name="language"]')!, "value", "ja");
    ui.root.querySelector<HTMLFormElement>("[data-torrent-subtitle-search]")!
      .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await ui.settle();
    const search = ui.sent().at(-1)!;
    expect(search.payload).toEqual({ operation: "subtitle_search", task_id: TASK_ID,
      inventory_revision: 1, file_index: 10, language: "ja", query: "Show S01E01" });
    expect(search.payload).not.toHaveProperty("path");
    expect(() => validateTorrentActionPayload(search.payload)).not.toThrow();
    ui.publish(search.requestId, 43, {
      operation: "subtitle_search", subtitle_action: "search", task_id: TASK_ID,
      inventory_revision: 1, file_index: 10, target_stamp: "opaque-target-stamp",
      candidates: [{ file_id: 654, name: "Show.S01E01.ja.srt", language: "Japanese",
        release: "Example release", exact_match: true }],
    });
    expect(ui.root.textContent).toContain("Japanese");
    expect(ui.root.textContent).toContain("Example release");
    expect(ui.root.textContent).toContain("Exact match");
    expect(ui.sent().filter(({ payload }) => payload.operation === "subtitle_download")).toHaveLength(0);

    ui.root.querySelector<HTMLButtonElement>('[data-torrent-subtitle-download="654"]')!.click();
    await ui.settle();
    const download = ui.sent().at(-1)!;
    expect(download.payload).toEqual({ operation: "subtitle_download", task_id: TASK_ID,
      inventory_revision: 1, file_index: 10, search_seq: 43, file_id: 654 });
    expect(() => validateTorrentActionPayload(download.payload)).not.toThrow();
    ui.publish(download.requestId, 44, {
      operation: "subtitle_download", subtitle_action: "download", filename: "Show.S01E01.ja.srt",
    });
    expect(ui.root.textContent).toContain("Downloaded Show.S01E01.ja.srt");
    ui.view.dispose();
  });

  it("preserves unsubmitted subtitle search fields across background snapshot renders", async () => {
    const ui = mount();
    ui.view.open(TASK_ID);
    await ui.settle();
    const musicDetail = sentAt(ui.sent());
    ui.publish(musicDetail.requestId, 60, detailResult());
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-show-all-files]")!.click();
    await ui.settle();
    const allFiles = ui.sent().at(-1)!;
    ui.publish(allFiles.requestId, 61, detailResult({ filter: "all", entries: [
      { kind: "file", index: 14, path: "Series/Show S01E02.mkv", size: 8192, progress: 1,
        complete: true, is_video: true, selected: false, supported_music: false,
        needs_reconfirm: false, music_stage: null },
    ] }));
    ui.root.querySelector<HTMLButtonElement>('[data-torrent-subtitles="14"]')!.click();

    const language = ui.root.querySelector('[data-torrent-subtitle-search] select[name="language"]')!;
    for (const option of language.querySelectorAll("option")) {
      Reflect.set(option, "selected", Reflect.get(option, "value") === "ja");
    }
    expect(Reflect.get(language, "value")).toBe("ja");
    language.dispatchEvent(new Event("change", { bubbles: true }));
    const query = ui.root.querySelector<HTMLInputElement>('[data-torrent-subtitle-search] input[name="query"]')!;
    query.value = "Show S01E02";
    query.focus();
    query.setSelectionRange(5, 5);
    query.dispatchEvent(new Event("input", { bubbles: true }));

    ui.publish("background-refresh", 62, {
      operation: "catalog", page: 0, page_size: 50, total: 0, has_more: false, query: "", rows: [],
    });

    const restoredLanguage = ui.root.querySelector('[data-torrent-subtitle-search] select[name="language"]')!;
    const restoredQuery = ui.root.querySelector<HTMLInputElement>('[data-torrent-subtitle-search] input[name="query"]')!;
    expect(Reflect.get(restoredLanguage, "value")).toBe("ja");
    expect(restoredQuery.value).toBe("Show S01E02");
    expect(document.activeElement).toBe(restoredQuery);
    expect(restoredQuery.selectionStart).toBe(5);
    expect(restoredQuery.selectionEnd).toBe(5);
    expect(ui.sent().filter(({ payload }) => payload.operation === "subtitle_search")).toHaveLength(0);

    ui.root.querySelector<HTMLFormElement>("[data-torrent-subtitle-search]")!
      .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await ui.settle();
    expect(ui.sent().at(-1)?.payload).toEqual({ operation: "subtitle_search", task_id: TASK_ID,
      inventory_revision: 1, file_index: 14, language: "ja", query: "Show S01E02" });
    ui.view.dispose();
  });

  it("hides subtitle candidates when a completed search response is bound to a different video", async () => {
    const ui = mount();
    ui.view.open(TASK_ID);
    await ui.settle();
    const musicDetail = sentAt(ui.sent());
    ui.publish(musicDetail.requestId, 50, detailResult());
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-show-all-files]")!.click();
    await ui.settle();
    const allFiles = ui.sent().at(-1)!;
    ui.publish(allFiles.requestId, 51, detailResult({ filter: "all", entries: [
      { kind: "file", index: 13, path: "Movie.mkv", size: 8192, progress: 1,
        complete: true, is_video: true, selected: false, supported_music: false,
        needs_reconfirm: false, music_stage: null },
    ] }));
    ui.root.querySelector<HTMLButtonElement>('[data-torrent-subtitles="13"]')!.click();
    ui.root.querySelector<HTMLFormElement>("[data-torrent-subtitle-search]")!
      .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await ui.settle();
    const search = ui.sent().at(-1)!;
    ui.publish(search.requestId, 52, {
      operation: "subtitle_search", subtitle_action: "search", task_id: "another-task",
      inventory_revision: 1, file_index: 13, target_stamp: "opaque-target-stamp",
      candidates: [{ file_id: 701, name: "Wrong.srt", language: "English", release: "Other", exact_match: true }],
    });
    expect(ui.root.textContent).toContain("search response did not match this video");
    expect(ui.root.textContent).not.toContain("Wrong.srt");
    expect(ui.root.querySelector("[data-torrent-subtitle-download]")).toBeNull();
    ui.view.dispose();
  });

  it("shows incomplete and failed results, validates pause/resume payloads, and starts no idle actions", async () => {
    const ui = mount();
    ui.view.open();
    await ui.settle();
    const first = sentAt(ui.sent());
    ui.publish(first.requestId, 40, {
      operation: "catalog", page: 0, page_size: 50, total: 1, has_more: false, query: "",
      rows: [{ hash: HASH, name: "Paused torrent", state: "pausedDL", progress: 0.8, size: 10 }],
    });
    expect(ui.root.textContent).toContain("Resume");
    const before = ui.submit.mock.calls.length;
    ui.republish();
    expect(ui.submit).toHaveBeenCalledTimes(before);
    ui.root.querySelector<HTMLButtonElement>("[data-torrent-control]")!.click();
    await ui.settle();
    const control = ui.sent().at(-1)!;
    expect(control.payload).toEqual({ operation: "control", hash: HASH, control: "resume" });
    expect(() => validateTorrentActionPayload(control.payload)).not.toThrow();

    ui.publish(control.requestId, 41, { operation: "control", hash: HASH, control: "resume", applied: true });
    expect(ui.sent().at(-1)?.payload).toMatchObject({ operation: "catalog", page: 0, query: "" });

    const refresh = ui.sent().at(-1)!;
    ui.publish(refresh.requestId, 42, { operation: "catalog", page: 0, page_size: 50, total: 1, has_more: false, query: "", rows: [] }, { details_incomplete: true });
    expect(ui.root.textContent).toContain("incomplete or expired");
    expect(() => validateTorrentActionPayload({ operation: "control", hash: HASH, control: "pause", actor_user_id: "1" })).toThrow();
    expect(() => validateTorrentActionPayload({ operation: "catalog", page: 0, query: "\u0000" })).toThrow();
    ui.view.dispose();
  });
});
