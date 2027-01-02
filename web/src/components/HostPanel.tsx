import {
  ChevronDown,
  ChevronRight,
  FolderGit2,
  MessageSquarePlus,
  Monitor,
  Plus,
  RefreshCw,
  SlidersHorizontal,
  Trash2,
  X,
} from "lucide-react";
import { useState } from "react";
import { t } from "../i18n";
import {
  type NetworkPreference,
  type PairedHostRecord,
  displayChatTitle,
  doesChatSummaryNeedAttention,
  getRelayUrls,
  isChatSummaryWorking,
} from "../protocol/types";
import { useAppStore } from "../state/appStore";
import { ConnectionBadge } from "./ConnectionBadge";

export function HostPanel() {
  const locale = useAppStore((s) => s.locale);
  const hosts = useAppStore((s) => s.hosts);
  const hostStates = useAppStore((s) => s.hostStates);
  const hostData = useAppStore((s) => s.hostData);
  const selectedChat = useAppStore((s) => s.selectedChat);
  const selectChat = useAppStore((s) => s.selectChat);
  const openPairingModal = useAppStore((s) => s.openPairingModal);
  const retryHost = useAppStore((s) => s.retryHost);
  const loadMoreChats = useAppStore((s) => s.loadMoreChats);
  const createChat = useAppStore((s) => s.createChat);
  const forgetHost = useAppStore((s) => s.forgetHost);
  const renameHost = useAppStore((s) => s.renameHost);
  const updateHostEndpoints = useAppStore((s) => s.updateHostEndpoints);
  const showToast = useAppStore((s) => s.showToast);

  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  const [newChatHostId, setNewChatHostId] = useState<string | null>(null);
  const [newChatWorkspace, setNewChatWorkspace] = useState("");
  const [newChatProvider, setNewChatProvider] = useState("");
  const [newChatTitle, setNewChatTitle] = useState("");
  const [creating, setCreating] = useState(false);

  const [editingHost, setEditingHost] = useState<PairedHostRecord | null>(null);
  const [editName, setEditName] = useState("");
  const [editManualLan, setEditManualLan] = useState("");
  const [editCustomWss, setEditCustomWss] = useState("");
  const [editPref, setEditPref] = useState<string>("inherit");

  function openNewChat(hostId: string) {
    const data = hostData[hostId];
    const ws = data?.workspaces[0];
    const prov =
      data?.providers.find((p) => p.id === ws?.defaultProviderId && p.enabled) ??
      data?.providers.find((p) => p.enabled) ??
      data?.providers[0];

    setNewChatHostId(hostId);
    setNewChatWorkspace(ws?.id ?? "");
    setNewChatProvider(prov?.id ?? "");
    setNewChatTitle("");
  }

  function openHostEditor(host: PairedHostRecord) {
    setEditingHost(host);
    setEditName(host.hostName);
    setEditManualLan(host.manualLanAddresses.join(", "));
    setEditCustomWss(host.lanWssUrls.join(", "));
    setEditPref(host.networkPreference ?? "inherit");
  }

  async function saveHostSettings() {
    if (!editingHost) return;

    try {
      if (editName.trim() && editName.trim() !== editingHost.hostName) {
        await renameHost(editingHost.hostId, editName.trim());
      }

      await updateHostEndpoints(editingHost.hostId, {
        manualLanAddresses: editManualLan
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
        lanWssUrls: editCustomWss
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
        networkPreference:
          editPref === "inherit" ? undefined : (editPref as NetworkPreference),
      });

      setEditingHost(null);
      showToast("success", t(locale, "save"));
    } catch (err) {
      showToast("error", String(err));
    }
  }

  async function handleCreateChat() {
    if (!newChatHostId || !newChatWorkspace || !newChatProvider) return;
    setCreating(true);
    try {
      await createChat(newChatHostId, newChatWorkspace, newChatProvider, newChatTitle);
      setNewChatHostId(null);
    } catch (err) {
      showToast("error", String(err));
    } finally {
      setCreating(false);
    }
  }

  return (
    <div className="flex flex-col h-full min-h-0 overflow-hidden">
      <div
        className="shrink-0 flex items-center justify-between px-4 pb-3 safe-top-bar panel-top-bar border-b"
        style={{ borderColor: "var(--nmd-rule)" }}
      >
        <span className="text-sm font-semibold">{t(locale, "hosts")}</span>
        <button
          type="button"
          onClick={() => openPairingModal()}
          className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1.5 text-xs font-medium cursor-pointer"
          style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
        >
          <Plus className="h-3.5 w-3.5" />
          {t(locale, "pairComputer")}
        </button>
      </div>

      <div className="flex-1 min-h-0 scroll-region p-3 space-y-3">
        {hosts.length === 0 ? (
          <div className="text-center py-8 px-4 space-y-2">
            <p className="text-sm font-medium">{t(locale, "noHostsTitle")}</p>
            <p className="text-xs" style={{ color: "var(--nmd-secondary)" }}>
              {t(locale, "noHostsDesc")}
            </p>
          </div>
        ) : (
          hosts.map((host) => {
            const st = hostStates[host.hostId];
            const data = hostData[host.hostId];
            const isOnline = st?.status === "online";
            const isCollapsed = collapsed[host.hostId] ?? false;

            const activeChats = (data?.chats ?? []).filter(
              (c) => c.lifecycle === "open" && c.chatType !== "side",
            );

            return (
              <div
                key={host.hostId}
                className="rounded-2xl border overflow-hidden"
                style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
              >
                <div className="p-3 flex items-center justify-between gap-2">
                  <button
                    type="button"
                    onClick={() =>
                      setCollapsed((c) => ({ ...c, [host.hostId]: !isCollapsed }))
                    }
                    className="flex items-center gap-2 min-w-0 flex-1 text-left cursor-pointer"
                  >
                    {isCollapsed ? (
                      <ChevronRight className="h-4 w-4 shrink-0" />
                    ) : (
                      <ChevronDown className="h-4 w-4 shrink-0" />
                    )}
                    <Monitor className="h-4 w-4 shrink-0" style={{ color: "var(--nmd-accent)" }} />
                    <div className="min-w-0">
                      <div className="text-sm font-semibold truncate">{host.hostName}</div>
                      <div className="mt-0.5">
                        <ConnectionBadge state={st} />
                      </div>
                    </div>
                  </button>

                  <div className="flex items-center gap-1 shrink-0">
                    {isOnline && (
                      <button
                        type="button"
                        onClick={() => openNewChat(host.hostId)}
                        className="rounded-lg p-1.5 hover:opacity-80 cursor-pointer"
                        style={{ background: "var(--nmd-fill)" }}
                        title={t(locale, "newChat")}
                      >
                        <MessageSquarePlus className="h-3.5 w-3.5" />
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => retryHost(host.hostId)}
                      className="rounded-lg p-1.5 hover:opacity-80 cursor-pointer"
                      style={{ background: "var(--nmd-fill)" }}
                      title={t(locale, "retry")}
                    >
                      <RefreshCw className="h-3.5 w-3.5" />
                    </button>
                    <button
                      type="button"
                      onClick={() => openHostEditor(host)}
                      className="rounded-lg p-1.5 hover:opacity-80 cursor-pointer"
                      style={{ background: "var(--nmd-fill)" }}
                      title={t(locale, "hostSettings")}
                    >
                      <SlidersHorizontal className="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>

                {!isCollapsed && (
                  <div
                    className="border-t px-2 py-2 space-y-2"
                    style={{ borderColor: "var(--nmd-rule)" }}
                  >
                    {(data?.workspaces ?? []).map((ws) => {
                      const wsChats = activeChats
                        .filter((c) => c.workspaceId === ws.id)
                        .sort((a, b) => b.updatedAtMs - a.updatedAtMs);

                      return (
                        <div key={ws.id} className="space-y-1">
                          <div
                            className="flex items-center gap-1.5 px-2 py-1 text-[11px] font-semibold"
                            style={{ color: "var(--nmd-secondary)" }}
                          >
                            <FolderGit2 className="h-3.5 w-3.5 shrink-0" />
                            <span className="truncate">{ws.name}</span>
                            {ws.gitBranch && (
                              <span
                                className="rounded px-1.5 py-0.2 text-[10px] font-mono shrink-0"
                                style={{ background: "var(--nmd-fill)" }}
                              >
                                {ws.gitBranch}
                              </span>
                            )}
                          </div>

                          {wsChats.map((chat) => {
                            const selected =
                              selectedChat?.hostId === host.hostId &&
                              selectedChat?.chatId === chat.chatId;

                            const needsAttn = doesChatSummaryNeedAttention(chat);
                            const working = isChatSummaryWorking(chat);

                            return (
                              <button
                                key={chat.chatId}
                                type="button"
                                onClick={() =>
                                  void selectChat(host.hostId, chat.chatId, chat.isHibernated)
                                }
                                className="w-full text-left rounded-xl px-2.5 py-2 flex items-center justify-between gap-2 text-xs cursor-pointer transition-colors"
                                style={{
                                  background: selected ? "var(--nmd-bubble)" : "transparent",
                                  color: "var(--nmd-ink)",
                                }}
                              >
                                <span className="truncate font-medium">
                                  {displayChatTitle(chat)}
                                </span>
                                <span className="flex items-center gap-1 shrink-0">
                                  {needsAttn && (
                                    <span
                                      className="h-2 w-2 rounded-full"
                                      style={{ background: "var(--nmd-attention)" }}
                                    />
                                  )}
                                  {working && (
                                    <span
                                      className="h-2 w-2 rounded-full"
                                      style={{ background: "var(--nmd-online)" }}
                                    />
                                  )}
                                </span>
                              </button>
                            );
                          })}
                        </div>
                      );
                    })}

                    {data?.hasMoreChats && isOnline && (
                      <button
                        type="button"
                        onClick={() => void loadMoreChats(host.hostId)}
                        className="w-full rounded-xl px-2.5 py-1.5 text-center text-xs font-medium cursor-pointer hover:opacity-80"
                        style={{ background: "var(--nmd-fill)", color: "var(--nmd-accent)" }}
                      >
                        {t(locale, "loadOlder")}
                      </button>
                    )}
                  </div>
                )}
              </div>
            );
          })
        )}
      </div>

      {/* Create New Chat Modal */}
      {newChatHostId && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center p-4"
          style={{ background: "rgba(0,0,0,0.48)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) setNewChatHostId(null);
          }}
        >
          <div
            className="w-full max-w-md rounded-2xl p-5 border shadow-xl space-y-3"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div className="flex items-center justify-between">
              <h3 className="text-sm font-semibold">{t(locale, "newChat")}</h3>
              <button
                type="button"
                onClick={() => setNewChatHostId(null)}
                className="rounded-lg p-1 cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            <div className="space-y-2.5 text-xs">
              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "workspace")}
                </label>
                <select
                  value={newChatWorkspace}
                  onChange={(e) => setNewChatWorkspace(e.target.value)}
                  className="w-full rounded-xl p-2.5 border"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                >
                  {(hostData[newChatHostId]?.workspaces ?? []).map((ws) => (
                    <option key={ws.id} value={ws.id}>
                      {ws.name}
                    </option>
                  ))}
                </select>
              </div>

              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "provider")}
                </label>
                <select
                  value={newChatProvider}
                  onChange={(e) => setNewChatProvider(e.target.value)}
                  className="w-full rounded-xl p-2.5 border"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                >
                  {(hostData[newChatHostId]?.providers ?? [])
                    .filter((p) => p.enabled)
                    .map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name}
                      </option>
                    ))}
                </select>
              </div>

              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "optionalTitle")}
                </label>
                <input
                  type="text"
                  value={newChatTitle}
                  onChange={(e) => setNewChatTitle(e.target.value)}
                  className="w-full rounded-xl p-2.5 border outline-none"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                />
              </div>
            </div>

            <div className="flex justify-end gap-2 pt-2">
              <button
                type="button"
                onClick={() => setNewChatHostId(null)}
                className="rounded-xl px-4 py-2 text-xs font-medium cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                {t(locale, "cancel")}
              </button>
              <button
                type="button"
                disabled={creating || !newChatWorkspace || !newChatProvider}
                onClick={() => void handleCreateChat()}
                className="rounded-xl px-4 py-2 text-xs font-semibold cursor-pointer disabled:opacity-50"
                style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
              >
                {t(locale, "createChat")}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Host Connection Settings Modal */}
      {editingHost && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center p-4"
          style={{ background: "rgba(0,0,0,0.48)" }}
          onClick={(e) => {
            if (e.target === e.currentTarget) setEditingHost(null);
          }}
        >
          <div
            className="w-full max-w-md rounded-2xl p-5 border shadow-xl space-y-3"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            <div className="flex items-center justify-between">
              <h3 className="text-sm font-semibold">{t(locale, "hostSettings")}</h3>
              <button
                type="button"
                onClick={() => setEditingHost(null)}
                className="rounded-lg p-1 cursor-pointer"
                style={{ background: "var(--nmd-fill)" }}
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            <div className="space-y-3 text-xs">
              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "rename")}
                </label>
                <input
                  type="text"
                  value={editName}
                  onChange={(e) => setEditName(e.target.value)}
                  className="w-full rounded-xl p-2.5 border outline-none"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                />
              </div>

              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "networkMode")}
                </label>
                <select
                  value={editPref}
                  onChange={(e) => setEditPref(e.target.value)}
                  className="w-full rounded-xl p-2.5 border"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                >
                  <option value="inherit">{t(locale, "inheritGlobal")}</option>
                  <option value="auto">{t(locale, "networkAuto")}</option>
                  <option value="lan_only">{t(locale, "networkLanOnly")}</option>
                  <option value="relay_only">{t(locale, "networkRelayOnly")}</option>
                </select>
              </div>

              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "manualLanLabel")}
                </label>
                <input
                  type="text"
                  value={editManualLan}
                  onChange={(e) => setEditManualLan(e.target.value)}
                  placeholder="192.168.1.20:47470, 100.64.0.5:47470"
                  className="w-full rounded-xl p-2.5 border font-mono outline-none"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                />
              </div>

              <div>
                <label className="block mb-1 font-medium" style={{ color: "var(--nmd-secondary)" }}>
                  {t(locale, "customWssLabel")}
                </label>
                <input
                  type="text"
                  value={editCustomWss}
                  onChange={(e) => setEditCustomWss(e.target.value)}
                  placeholder="wss://mac-studio.tailnet.ts.net/v4"
                  className="w-full rounded-xl p-2.5 border font-mono outline-none"
                  style={{
                    background: "var(--nmd-card)",
                    borderColor: "var(--nmd-rule)",
                    color: "var(--nmd-ink)",
                  }}
                />
              </div>

              <div className="text-[11px] font-mono space-y-0.5" style={{ color: "var(--nmd-tertiary)" }}>
                <div>Host ID: {editingHost.hostId}</div>
                <div>Auto LAN: {editingHost.lanAddresses.join(", ") || "—"}</div>
                <div>WT Certs: {editingHost.lanWtCertHashes.length} pinned</div>
                <div>
                  Relay: {getRelayUrls(editingHost.relay).join(" → ") || "Not configured"}
                </div>
              </div>
            </div>

            <div className="flex items-center justify-between pt-2">
              <button
                type="button"
                onClick={() => {
                  const id = editingHost.hostId;
                  setEditingHost(null);
                  void forgetHost(id);
                }}
                className="inline-flex items-center gap-1 rounded-xl px-3 py-2 text-xs font-medium cursor-pointer"
                style={{ color: "var(--nmd-danger)", background: "var(--nmd-fill)" }}
              >
                <Trash2 className="h-3.5 w-3.5" />
                {t(locale, "forgetHost")}
              </button>

              <div className="flex gap-2">
                <button
                  type="button"
                  onClick={() => setEditingHost(null)}
                  className="rounded-xl px-3.5 py-2 text-xs font-medium cursor-pointer"
                  style={{ background: "var(--nmd-fill)" }}
                >
                  {t(locale, "cancel")}
                </button>
                <button
                  type="button"
                  onClick={() => void saveHostSettings()}
                  className="rounded-xl px-4 py-2 text-xs font-semibold cursor-pointer"
                  style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
                >
                  {t(locale, "save")}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
