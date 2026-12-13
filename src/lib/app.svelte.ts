// The app's state and actions, shared by all components. Svelte 5 runes: the `.svelte.ts`
// extension is what allows `$state` and `$derived` outside a component.
import { idAfter, insertByDate, isNewer, leavesList, marksReadOnOpen } from "./actions";
import * as api from "./api";
import { summarizeOutbox } from "./outbox";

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

  #listSeq = 0;
  #messageSeq = 0;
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
      void this.sendNow(true); // a hint only: changes that waited for the network can go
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
   * is lost when it fails: the changes stay and the status says why.
   */
  async sendNow(allAccounts = false) {
    const accounts = allAccounts ? this.accounts : this.inScope;
    const ids = accounts.filter((a) => (this.outbox[a.id]?.pending ?? 0) > 0).map((a) => a.id);
    if (ids.length === 0) return;
    try {
      for (const status of await api.outboxSendNow(ids)) this.#outboxChanged(status);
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
    this.scope = scope;
    saveScope(scope);
    this.reports = [];
    void this.reloadList();
  }

  setFolder(id: string) {
    this.closeMessage();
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
    this.messageLoading = true;
    try {
      const view = await api.getMessage(id);
      if (seq !== this.#messageSeq) return;
      this.current = view;
      const row = this.rows.find((r) => r.id === id);
      if (row) row.has_body = true; // it can be read offline from now on
      // Opening a message reads it. Works offline like any action: Gmail hears of it later.
      if (marksReadOnOpen(view)) void this.act(id, "mark_read");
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
   */
  async act(messageId: number, action: api.Action) {
    const order = this.navRows; // before the change: the next message is chosen from it
    try {
      const row = await api.actOnMessage(messageId, action);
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
    } catch (e) {
      this.fail(e);
      await this.reloadList(); // show what is really stored
    }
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
