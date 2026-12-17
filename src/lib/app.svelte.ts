// The app's state and actions, shared by all components. Svelte 5 runes: the `.svelte.ts`
// extension is what allows `$state` and `$derived` outside a component.
import { idAfter, insertByDate, isNewer, leavesList, marksReadOnOpen } from "./actions";
import * as api from "./api";
import { summarizeOutbox } from "./outbox";
import {
  bulkButtons,
  limitText,
  prune,
  selectAllLoaded,
  selectAllText,
  selectRange,
  selectedRows,
  selectionAfter,
  toggle,
  type Selection,
} from "./selection";
import {
  saveAllText,
  saveErrorText,
  saveable,
  type SaveAllState,
  type SaveState,
} from "./attachments";
import { UndoToast, toastText, type ToastState } from "./undoToast";

/** What the list shows and what Sync does: every account, or one account by id. */
export type Scope = "all" | number;

const SCOPE_KEY = "patra.scope";
const SEARCH_ORDER_KEY = "patra.searchOrder";
const PAGE_SIZE = 50;
/** Rows the Starred section shows. Rust sends at most this many; `starredTotal` counts them all. */
export const STARRED_SHOWN = 100;

type Busy = "" | "login" | "sync" | "logout";

function loadScope(): Scope {
  try {
    const raw = localStorage.getItem(SCOPE_KEY);
    if (raw && raw !== "all") {
      const id = Number(raw);
      if (Number.isInteger(id)) return id;
    }
  } catch {
    // storage unavailable: use the default
  }
  return "all";
}

function saveScope(scope: Scope) {
  try {
    localStorage.setItem(SCOPE_KEY, String(scope));
  } catch {
    // storage unavailable: the choice is not remembered
  }
}

function loadSearchOrder(): api.SearchOrder {
  try {
    const raw = localStorage.getItem(SEARCH_ORDER_KEY);
    if (raw === "best" || raw === "newest" || raw === "oldest") return raw;
  } catch {
    // storage unavailable: use the default
  }
  return "best";
}

function saveSearchOrder(order: api.SearchOrder) {
  try {
    localStorage.setItem(SEARCH_ORDER_KEY, order);
  } catch {
    // storage unavailable: the choice is not remembered
  }
}

class App {
  accounts = $state<api.Account[]>([]);
  /** True after the first local load. Nothing before that needs the network. */
  ready = $state(false);
  scope = $state<Scope>("all");
  folderId = $state("INBOX");

  rows = $state<api.MessageRow[]>([]);
  next = $state<api.Cursor | null>(null);
  listLoading = $state(false);

  /** The Starred section above the list. Empty when it does not apply (search, Trash, Spam). */
  starred = $state<api.MessageRow[]>([]);
  /** Starred messages in the folder and scope, also those past the rows shown. */
  starredTotal = $state(0);
  /** The section is folded. Remembered for this session only. */
  starredCollapsed = $state(false);

  /** Per account: changes that Gmail has not confirmed yet, and what the last send did. */
  outbox = $state<Record<number, api.OutboxStatus>>({});

  busy = $state<Busy>("");
  error = $state<api.AppError | null>(null);
  /** The last network action could not reach Google. */
  offline = $state(false);
  /** The browser's own hint. Unreliable, so Rust errors set `offline` too. */
  browserOffline = $state(false);
  authUrl = $state("");
  /** Messages stored per account while a sync runs. */
  progress = $state<Record<number, number>>({});
  /** Per-account results of the last sync. */
  reports = $state<api.SyncReport[]>([]);

  /** The search in effect: the text typed, trimmed. Empty means the folder list is shown. */
  query = $state("");
  searchOrder = $state<api.SearchOrder>("best");
  /** Where the next page of search results starts, or `null` on the last page. */
  searchNext = $state<api.SearchNext | null>(null);
  /** What the last search answered besides the rows. */
  searchInfo = $state<{ coverage: api.SearchPage["coverage"]; ignored: string[] } | null>(null);

  /** The message open in the reading pane, or `null`. */
  selectedId = $state<number | null>(null);
  current = $state<api.MessageView | null>(null);
  messageLoading = $state(false);
  messageError = $state<api.AppError | null>(null);
  /** Remote images were allowed for the open message. Not saved: reset for every message. */
  loadImages = $state(false);
  /** What each attachment's Save button did, by attachment id. Cleared for every message. */
  saves = $state<Record<number, SaveState>>({});
  /** What Save all did for the open message, or `null`. Cleared for every message. */
  saveAllState = $state<SaveAllState | null>(null);

  /**
   * The ids of the ticked messages. Never changed in place: every change is a new set. Select mode
   * is "this is not empty".
   */
  selected = $state<ReadonlySet<number>>(new Set());
  /** What the last selection change says to the user: "Selected 50 loaded messages.", the limit. */
  selectionNote = $state("");

  /** The undo toast on screen: what it says and the token to undo with, or `null`. */
  undoToast = $state<ToastState | null>(null);
  readonly #toast = new UndoToast((toast) => (this.undoToast = toast));

  #listSeq = 0;
  #messageSeq = 0;
  /** The row ticked last: where Shift+click starts a range. */
  #anchorId: number | null = null;
  /** The list below the Starred section leaves starred messages out. */
  #excludingStarred = false;

  /** The accounts the current scope covers. */
  inScope = $derived(
    this.scope === "all" ? this.accounts : this.accounts.filter((a) => a.id === this.scope),
  );
  /** The outbox of the accounts on screen, for the line in the sync bar. */
  outboxSummary = $derived(
    summarizeOutbox(
      this.inScope.map((a) => this.outbox[a.id]).filter((s): s is api.OutboxStatus => !!s),
    ),
  );
  showOffline = $derived(this.offline || this.browserOffline);
  searchActive = $derived(this.query !== "");
  /** There is another page of the list or of the search results. */
  hasMore = $derived(this.searchActive ? this.searchNext !== null : this.next !== null);
  /** The Starred section is part of this view: not in search results, Trash or Spam. */
  starredApplies = $derived(
    !this.searchActive && this.folderId !== "TRASH" && this.folderId !== "SPAM",
  );
  /** The rows on screen in order, for moving through them: the section (unless folded), then the list. */
  navRows = $derived(this.starredCollapsed ? this.rows : [...this.starred, ...this.rows]);
  /** Every loaded row, also those in a folded Starred section: what a selection is made from. */
  loadedRows = $derived([...this.starred, ...this.rows]);
  /** Ticking a checkbox switches the list to select mode. */
  selectMode = $derived(this.selected.size > 0);
  /** The ticked rows, in list order. */
  selection = $derived(selectedRows(this.loadedRows, this.selected));
  /** The buttons of the selection bar: what the folder allows, with Star and Mark read resolved. */
  bulkActions = $derived(
    bulkButtons({ folderId: this.folderId, searching: this.searchActive }, this.selection),
  );
  folders = $derived(this.accounts[0]?.folders ?? []);
  folderName = $derived(this.folders.find((f) => f.id === this.folderId)?.name ?? this.folderId);

  /** Numbers for the selected folder across the accounts in scope. */
  summary = $derived.by(() => {
    let stored = 0;
    let unsynced = 0;
    let total = 0;
    let totalKnown = this.folderId === "INBOX";
    let oldest: number | null = null;
    for (const account of this.inScope) {
      const folder = account.folders.find((f) => f.id === this.folderId);
      stored += folder?.stored ?? 0;
      if (!folder?.synced) unsynced += 1;
      if (this.folderId === "INBOX") {
        if (account.inbox_total === null) {
          totalKnown = false;
        } else {
          total += account.inbox_total;
          const at = account.inbox_total_at;
          if (at !== null && (oldest === null || at < oldest)) oldest = at;
        }
      }
    }
    return { stored, unsynced, total: totalKnown ? total : null, totalAt: oldest };
  });

  /** Local start: nothing here waits for the network. Returns a cleanup function. */
  async start(): Promise<() => void> {
    this.scope = loadScope();
    this.searchOrder = loadSearchOrder();
    this.browserOffline = !navigator.onLine;
    const onOnline = () => {
      this.browserOffline = false;
      void this.refreshAll();
      void this.sendNow(true, false); // a hint only: changes that waited for the network can go
    };
    const onOffline = () => {
      this.browserOffline = true;
    };
    window.addEventListener("online", onOnline);
    window.addEventListener("offline", onOffline);
    const unlisten = await Promise.all([
      api.onAuthUrl((url) => (this.authUrl = url)),
      api.onSyncProgress((p) => (this.progress = { ...this.progress, [p.account_id]: p.stored })),
      api.onOutbox((s) => this.#outboxChanged(s)),
    ]);

    try {
      await this.loadAccounts();
      await this.loadOutbox();
      await this.reloadList();
    } catch (e) {
      this.fail(e);
    }
    this.ready = true;
    void this.refreshAll(); // network, in the background

    return () => {
      window.removeEventListener("online", onOnline);
      window.removeEventListener("offline", onOffline);
      this.#toast.dismiss();
      unlisten.forEach((f) => f());
    };
  }

  fail(e: unknown) {
    const error = api.toAppError(e);
    if (error.kind === "offline") {
      this.offline = true;
    } else {
      this.error = error;
    }
  }

  async #run(task: Busy, action: () => Promise<void>) {
    if (this.busy !== "") return;
    this.busy = task;
    this.error = null;
    try {
      await action();
    } catch (e) {
      this.fail(e);
    } finally {
      this.busy = "";
      this.authUrl = "";
      this.progress = {};
    }
  }

  /** Reads how many changes wait in each account's outbox (local, works offline). */
  async loadOutbox() {
    const all = await api.outboxStatus();
    this.outbox = Object.fromEntries(all.map((s) => [s.account_id, s]));
  }

  /** The outbox of one account changed: a send started or ended, or the count changed. */
  #outboxChanged(status: api.OutboxStatus) {
    const before = this.outbox[status.account_id];
    this.outbox = { ...this.outbox, [status.account_id]: status };
    const kind = status.error?.kind;
    if (kind === "offline") this.offline = true;
    if (kind === "needs_login" || kind === "needs_scope") {
      void this.loadAccounts(); // the account now says "sign in needed"
    }
    if (before?.sending && !status.sending) {
      if (!status.error) this.offline = false; // the send reached Gmail
      void this.loadAccounts(); // stored counts: a trashed message may have left the device
      if (status.dropped.length > 0) void this.reloadList(); // the dropped message shows Gmail's labels
    }
  }

  /**
   * Sends the changes that wait for Gmail now. Resolves when the sends have finished. Nothing
   * is lost when it fails: the changes stay and the status says why. The Send now button skips
   * the 5-second undo hold; the `online` event (`skipHold` false) does not.
   */
  async sendNow(allAccounts = false, skipHold = true) {
    if (skipHold) this.#toast.dismiss(); // the user asked to send now: there is no undo any more
    const accounts = allAccounts ? this.accounts : this.inScope;
    const ids = accounts.filter((a) => (this.outbox[a.id]?.pending ?? 0) > 0).map((a) => a.id);
    if (ids.length === 0) return;
    try {
      for (const status of await api.outboxSendNow(ids, skipHold)) this.#outboxChanged(status);
    } catch (e) {
      this.fail(e);
    }
  }

  /** Reads the accounts from SQLite. Falls back to "all" if the chosen account is gone. */
  async loadAccounts() {
    this.accounts = await api.accountsList();
    if (typeof this.scope === "number" && !this.accounts.some((a) => a.id === this.scope)) {
      this.scope = "all";
      saveScope("all");
    }
  }

  /** Forgets the last sync's result for one account: it is stale after a sign-in or sign-out. */
  #clearReport(accountId: number) {
    this.reports = this.reports.filter((r) => r.account_id !== accountId);
  }

  #accountFilter(): number | null {
    return this.scope === "all" ? null : this.scope;
  }

  /** Loads the first page: the search results when a search is in effect, else the folder list. */
  async reloadList() {
    const seq = ++this.#listSeq;
    this.listLoading = true;
    try {
      if (this.query !== "") {
        const page = await api.searchMessages(
          this.#accountFilter(),
          this.query,
          this.searchOrder,
          null,
          PAGE_SIZE,
        );
        if (seq !== this.#listSeq) return; // a newer request replaced this one
        this.rows = page.rows;
        this.next = null;
        this.starred = [];
        this.starredTotal = 0;
        this.#excludingStarred = false;
        this.searchNext = page.next;
        this.searchInfo = { coverage: page.coverage, ignored: page.ignored };
        this.#pruneSelection();
      } else {
        const applies = this.starredApplies;
        const [page, section] = await Promise.all([
          api.listMessages(this.#accountFilter(), this.folderId, null, PAGE_SIZE, applies),
          applies ? api.listStarred(this.#accountFilter(), this.folderId) : null,
        ]);
        if (seq !== this.#listSeq) return;
        this.rows = page.rows;
        this.next = page.next;
        this.starred = section?.rows ?? [];
        this.starredTotal = section?.total ?? 0;
        this.#excludingStarred = applies;
        this.searchNext = null;
        this.searchInfo = null;
        this.#pruneSelection();
      }
    } catch (e) {
      if (seq === this.#listSeq) this.fail(e);
    } finally {
      if (seq === this.#listSeq) this.listLoading = false;
    }
  }

  /** Loads the next page of the list or of the search results. */
  async loadMore() {
    if (this.listLoading) return;
    if (this.query !== "") {
      const position = this.searchNext;
      if (!position) return;
      const seq = ++this.#listSeq;
      this.listLoading = true;
      try {
        const page = await api.searchMessages(
          this.#accountFilter(),
          this.query,
          this.searchOrder,
          position,
          PAGE_SIZE,
        );
        if (seq !== this.#listSeq) return;
        // Best-match pages are cut by offset, so a changed index can repeat a row: skip those.
        const seen = new Set(this.rows.map((r) => r.id));
        this.rows = [...this.rows, ...page.rows.filter((r) => !seen.has(r.id))];
        this.searchNext = page.next;
        this.searchInfo = { coverage: page.coverage, ignored: page.ignored };
      } catch (e) {
        if (seq === this.#listSeq) this.fail(e);
      } finally {
        if (seq === this.#listSeq) this.listLoading = false;
      }
      return;
    }
    const cursor = this.next;
    if (!cursor) return;
    const seq = ++this.#listSeq;
    this.listLoading = true;
    try {
      const page = await api.listMessages(
        this.#accountFilter(),
        this.folderId,
        cursor,
        PAGE_SIZE,
        this.#excludingStarred,
      );
      if (seq !== this.#listSeq) return;
      this.rows = [...this.rows, ...page.rows];
      this.next = page.next;
    } catch (e) {
      if (seq === this.#listSeq) this.fail(e);
    } finally {
      if (seq === this.#listSeq) this.listLoading = false;
    }
  }

  /**
   * Applies the text of the search box. An empty text ends the search and brings back the folder
   * list. The scope (all accounts or one) still applies.
   */
  setQuery(text: string) {
    const query = text.trim();
    if (query === this.query) return;
    this.clearSelection(); // a new search is a new list
    this.query = query;
    this.searchNext = null;
    this.searchInfo = null;
    void this.reloadList();
  }

  /** Chooses how results are ordered. Remembered; takes effect now when a search is shown. */
  setSearchOrder(order: api.SearchOrder) {
    if (order === this.searchOrder) return;
    this.searchOrder = order;
    saveSearchOrder(order);
    if (this.query !== "") void this.reloadList();
  }

  setScope(scope: Scope) {
    this.closeMessage();
    this.clearSelection();
    this.scope = scope;
    saveScope(scope);
    this.reports = [];
    void this.reloadList();
  }

  setFolder(id: string) {
    this.closeMessage();
    this.clearSelection();
    this.folderId = id;
    this.reports = [];
    void this.reloadList();
  }

  /**
   * Opens a message in the reading pane. A message opened before needs no connection; the first
   * time it is downloaded. A newer click replaces an older one that is still loading.
   */
  async openMessage(id: number) {
    if (id === this.selectedId && this.current) return;
    const seq = ++this.#messageSeq;
    this.selectedId = id;
    this.current = null;
    this.messageError = null;
    this.loadImages = false;
    this.#clearSaves();
    this.messageLoading = true;
    try {
      const view = await api.getMessage(id);
      if (seq !== this.#messageSeq) return;
      this.current = view;
      const row = this.rows.find((r) => r.id === id);
      if (row) row.has_body = true; // it can be read offline from now on
      // Opening a message reads it. Works offline like any action: Gmail hears of it later.
      // The user did not take this action, so it offers no undo toast.
      if (marksReadOnOpen(view)) void this.act(id, "mark_read", false);
    } catch (e) {
      if (seq !== this.#messageSeq) return;
      const error = api.toAppError(e);
      if (error.kind === "offline") this.offline = true;
      if (error.kind === "needs_login") void this.loadAccounts(); // shows "sign in needed"
      this.messageError = error;
    } finally {
      if (seq === this.#messageSeq) this.messageLoading = false;
    }
  }

  /**
   * Archives, trashes, stars, ... one message. The change is applied to SQLite at once and sent
   * to Gmail later, so this works offline and never waits for the network. The list shows the
   * result straight away: a message that moved leaves it and the pane shows the next one below.
   * An undo toast follows (`announce`), except for the automatic mark read on open.
   */
  async act(messageId: number, action: api.Action, announce = true) {
    const order = this.navRows; // before the change: the next message is chosen from it
    try {
      const { rows, undo } = await api.actOnMessages([messageId], action);
      const row = rows[0];
      if (announce) this.#toast.show(toastText(action, 1), undo);
      const next = idAfter(order, messageId);
      if (leavesList(action, this.searchActive)) {
        this.#remove(row.id);
        if (this.selectedId === row.id) {
          if (next !== null) void this.openMessage(next);
          else this.closeMessage();
        }
      } else {
        this.#update(row);
        void this.#refreshOpen(row.id);
      }
      this.#pruneSelection();
    } catch (e) {
      this.fail(e);
      await this.reloadList(); // show what is really stored
    }
  }

  /**
   * Applies an action to every ticked message in one call (at most 500; the backend changes all
   * of them or none). A move (archive, trash, spam, ...) takes the rows out of the list, clears
   * the selection and ends select mode. A star or read change keeps the rows and the selection,
   * so actions can be chained.
   */
  async actOnSelection(action: api.Action) {
    const ids = this.selection.map((r) => r.id);
    if (ids.length === 0) return;
    try {
      const { rows, undo } = await api.actOnMessages(ids, action);
      this.#toast.show(toastText(action, ids.length), undo);
      const leaves = leavesList(action, this.searchActive);
      for (const row of rows) {
        if (leaves) this.#remove(row.id);
        else this.#update(row);
      }
      this.#setSelection(selectionAfter(this.selected, action, this.searchActive));
      this.selectionNote = "";
    } catch (e) {
      this.fail(e);
      await this.reloadList(); // nothing changed, or the list is stale: show what is stored
    }
  }

  /**
   * The Undo button of the toast: reverses the action it names. The change was held back from
   * Gmail, so a change still waiting is cancelled and nothing was sent. Then the list is read
   * again so the rows return to their place. "Too late to undo." when the 5 seconds were over.
   */
  async undo() {
    const id = this.#toast.take();
    if (id === null) return;
    try {
      await api.undoAction(id);
      void this.#refreshOpenMessage();
    } catch (e) {
      this.fail(e);
    }
    await this.reloadList(); // also after a failure: show what is really stored
  }

  /** Hides the undo toast (the × button). The change is still sent when its 5 seconds are over. */
  dismissUndo() {
    this.#toast.dismiss();
  }

  // ---- selecting many messages ------------------------------------------------------------

  /**
   * Ticks or unticks a row. With `extend` (Shift+click) it ticks the rows from the last ticked
   * row to this one. The first tick switches the list to select mode, which closes the reading
   * pane: selecting many and reading one are separate modes.
   */
  toggleSelected(id: number, extend = false) {
    const result: Selection = extend
      ? selectRange(this.selected, this.navRows, this.#anchorId, id)
      : toggle(this.selected, id);
    this.#anchorId = id;
    this.#applySelection(result, limitText());
  }

  /** "Select all loaded": every loaded row, up to 500. It says that only loaded rows count. */
  selectAllLoaded() {
    const result = selectAllLoaded(this.loadedRows);
    this.#anchorId = null;
    this.#setSelection(result.selected);
    this.selectionNote = selectAllText(result.selected.size, result.limited);
  }

  /** Unticks everything and leaves select mode. */
  clearSelection() {
    this.#anchorId = null;
    this.#setSelection(new Set());
    this.selectionNote = "";
  }

  #applySelection(result: Selection, limitedNote: string) {
    this.#setSelection(result.selected);
    this.selectionNote = result.limited ? limitedNote : "";
  }

  /** Sets the selection; entering select mode closes the reading pane. */
  #setSelection(next: ReadonlySet<number>) {
    const entering = this.selected.size === 0 && next.size > 0;
    this.selected = next;
    if (entering) this.closeMessage();
  }

  /** Forgets ticked rows that are no longer in the loaded list (a sync or reload changed it). */
  #pruneSelection() {
    if (this.selected.size === 0) return;
    const kept = prune(this.selected, [...this.starred, ...this.rows]);
    if (kept.size !== this.selected.size) this.selected = kept;
  }

  /** Takes a row out of the section and the list. */
  #remove(id: number) {
    if (this.starred.some((r) => r.id === id)) {
      this.starred = this.starred.filter((r) => r.id !== id);
      this.starredTotal = Math.max(0, this.starredTotal - 1);
    }
    this.rows = this.rows.filter((r) => r.id !== id);
  }

  /**
   * Shows a row whose star or read state changed. With the Starred section, a starred message
   * moves into it and an unstarred one returns to its date position in the list.
   */
  #update(row: api.MessageRow) {
    const inStarred = this.starred.some((r) => r.id === row.id);
    if (!this.#excludingStarred) {
      const shown = this.rows.find((r) => r.id === row.id);
      if (shown) Object.assign(shown, { is_read: row.is_read, is_starred: row.is_starred });
      return;
    }
    if (row.is_starred) {
      const before = this.rows.find((r) => r.id === row.id) ?? row;
      this.rows = this.rows.filter((r) => r.id !== row.id);
      if (!inStarred) this.starredTotal += 1;
      this.starred = insertByDate(this.starred, { ...before, ...row }).slice(0, STARRED_SHOWN);
      return;
    }
    if (inStarred) {
      this.starred = this.starred.filter((r) => r.id !== row.id);
      this.starredTotal = Math.max(0, this.starredTotal - 1);
    }
    // Back in the list at its date position, if that part of the list is loaded. Otherwise it
    // comes with a later page.
    const last = this.rows[this.rows.length - 1];
    if (this.next === null || !last || isNewer(row, last)) {
      this.rows = insertByDate(this.rows, row);
    } else {
      const shown = this.rows.find((r) => r.id === row.id);
      if (shown) Object.assign(shown, { is_read: row.is_read, is_starred: row.is_starred });
    }
  }

  /** After an undo: the open message, if any, shows its state again. */
  async #refreshOpenMessage() {
    if (this.selectedId !== null) await this.#refreshOpen(this.selectedId);
  }

  /** Reads the open message again from SQLite (no network): its buttons follow its new state. */
  async #refreshOpen(id: number) {
    if (this.selectedId !== id || !this.current) return;
    try {
      const view = await api.getMessage(id);
      if (this.selectedId === id) this.current = view;
    } catch {
      // The pane keeps what it shows. The next open reads it again.
    }
  }

  /** Closes the reading pane. */
  closeMessage() {
    this.#messageSeq++; // drop a download that is still running
    this.selectedId = null;
    this.current = null;
    this.messageError = null;
    this.messageLoading = false;
    this.loadImages = false;
    this.#clearSaves();
  }

  // ---- attachments ------------------------------------------------------------------------

  #clearSaves() {
    this.saves = {};
    this.saveAllState = null;
  }

  /**
   * Saves one attachment of the open message in the Downloads folder. It needs the network, so
   * offline it says so instead of failing silently. A result that arrives after the user opened
   * another message is dropped (attachment ids are only meaningful for their own message).
   */
  async saveAttachment(attachmentId: number) {
    if (this.saves[attachmentId]?.kind === "saving") return;
    const messageId = this.selectedId;
    const set = (state: SaveState) => {
      if (this.selectedId === messageId) this.saves = { ...this.saves, [attachmentId]: state };
    };
    set({ kind: "saving" });
    try {
      set({ kind: "saved", file: await api.saveAttachment(attachmentId) });
    } catch (e) {
      const error = this.#saveProblem(e);
      set({ kind: "failed", message: saveErrorText(error) });
    }
  }

  /** Saves every attachment of the open message except its inline images, into one new folder. */
  async saveAllAttachments() {
    const view = this.current;
    if (!view || this.saveAllState?.kind === "saving") return;
    const messageId = view.header.id;
    const total = saveable(view.body.attachments).length;
    const set = (state: SaveAllState) => {
      if (this.selectedId === messageId) this.saveAllState = state;
    };
    set({ kind: "saving" });
    try {
      const result = await api.saveAllAttachments(messageId);
      const partial = result.failed.length > 0;
      set({ kind: "done", text: saveAllText(result, total), folder: result.folder, partial });
    } catch (e) {
      set({ kind: "failed", message: saveErrorText(this.#saveProblem(e)) });
    }
  }

  /** Opens a saved file's folder in the file manager. */
  async showFolder(path: string) {
    try {
      await api.showFolder(path);
    } catch (e) {
      this.fail(e);
    }
  }

  /** A failed save as an `AppError`, with what it says about the connection and the sign-in. */
  #saveProblem(e: unknown): api.AppError {
    const error = api.toAppError(e);
    if (error.kind === "offline") this.offline = true;
    if (error.kind === "needs_login" || error.kind === "needs_scope") void this.loadAccounts();
    return error;
  }

  /** Opens a link from the message in the system browser. */
  async openLink(url: string) {
    try {
      await api.openLink(url);
    } catch (e) {
      this.fail(e);
    }
  }

  /** Accounts whose sign-in must be renewed. Unified sync skips them. */
  get needLogin(): api.Account[] {
    return this.inScope.filter((a) => a.auth === "needs_login");
  }

  /** Syncs the selected folder: all accounts at once in the unified view, else one account. */
  async sync() {
    const targets =
      this.scope === "all" ? this.inScope.filter((a) => a.auth !== "needs_login") : this.inScope;
    if (targets.length === 0) {
      this.error = { kind: "other", message: "No account can sync. Sign in first." };
      return;
    }
    await this.#run("sync", async () => {
      this.reports = [];
      this.reports = await api.syncAccounts(
        targets.map((a) => a.id),
        this.folderId,
      );
      const failed = this.reports.filter((r) => !r.ok);
      if (failed.some((r) => r.error?.kind === "offline")) {
        this.offline = true;
      } else if (this.reports.some((r) => r.ok)) {
        this.offline = false;
      }
      await this.loadAccounts(); // counts and sign-in state, from SQLite
      await this.reloadList();
    });
  }

  /** Opens the browser sign-in. Adds an account, or renews one with the same email. */
  async addAccount() {
    await this.#run("login", async () => {
      const account = await api.login();
      this.#clearReport(account.id); // a renewed account may still show its old sync error
      this.offline = false;
      await this.loadAccounts();
      await this.reloadList();
    });
  }

  /** Renews the sign-in of one account. A different Google account is rejected. */
  async signInAgain(accountId: number) {
    await this.#run("login", async () => {
      await api.login(accountId);
      this.#clearReport(accountId);
      this.offline = false;
      await this.loadAccounts();
      await this.reloadList();
    });
  }

  async removeAccount(id: number) {
    await this.#run("logout", async () => {
      await api.logout(id);
      if (this.current?.header.account_id === id) this.closeMessage();
      this.#clearReport(id);
      const { [id]: _removed, ...others } = this.outbox;
      this.outbox = others;
      if (this.scope === id) {
        this.scope = "all";
        saveScope("all");
      }
      await this.loadAccounts();
      await this.reloadList();
    });
  }

  /** Asks Gmail about every account (needs the network). Silent apart from the offline flag. */
  async refreshAll() {
    const results = await Promise.allSettled(this.accounts.map((a) => api.refreshAccount(a.id)));
    let sawOffline = false;
    let sawOk = false;
    const fresh = new Map<number, api.Account>();
    for (const r of results) {
      if (r.status === "fulfilled") {
        sawOk = true;
        fresh.set(r.value.id, r.value);
      } else if (api.toAppError(r.reason).kind === "offline") {
        sawOffline = true;
      }
    }
    this.accounts = this.accounts.map((a) => fresh.get(a.id) ?? a);
    if (sawOffline) this.offline = true;
    else if (sawOk) this.offline = false;
  }
}

export const app = new App();
