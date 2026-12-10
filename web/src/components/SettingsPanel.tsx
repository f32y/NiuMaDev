import { Bell, Copy, Download, Loader2, Shield, Smartphone, Trash2, Wifi } from "lucide-react";
import { useEffect, useState } from "react";
import { type Locale, t } from "../i18n";
import type { NetworkPreference } from "../protocol/types";
import { type ThemeMode, useAppStore } from "../state/appStore";
import { ALL_REMOTE_PUSH_KINDS, type RemotePushKind } from "../storage/pushCrypto";
import { isWebTransportSupported } from "../transport/lanWebTransport";
import {
  clearDiagnosticEntries,
  getDiagnosticEntries,
  subscribeDiagnostics,
} from "../transport/types";
import { isWebPushSupported } from "../transport/webPush";
import { isIosNonStandalone } from "./pwaEnv";

interface BeforeInstallPromptEvent extends Event {
  prompt(): Promise<void>;
}

export function SettingsPanel({
  installEvent,
  onClearInstallEvent,
}: {
  installEvent: BeforeInstallPromptEvent | null;
  onClearInstallEvent: () => void;
}) {
  const locale = useAppStore((s) => s.locale);
  const theme = useAppStore((s) => s.theme);
  const formattedDeviceId = useAppStore((s) => s.formattedDeviceId);
  const guestMode = useAppStore((s) => s.guestMode);
  const globalNetworkPref = useAppStore((s) => s.globalNetworkPref);
  const hosts = useAppStore((s) => s.hosts);
  const webPushEnabled = useAppStore((s) => s.webPushEnabled);
  const webPushBusy = useAppStore((s) => s.webPushBusy);
  const webPushKinds = useAppStore((s) => s.webPushKinds);
  const lnaPermission = useAppStore((s) => s.lnaPermission);
  const setTheme = useAppStore((s) => s.setTheme);
  const setLocale = useAppStore((s) => s.setLocale);
  const setGlobalNetworkPref = useAppStore((s) => s.setGlobalNetworkPref);
  const setGuestMode = useAppStore((s) => s.setGuestMode);
  const enableWebPush = useAppStore((s) => s.enableWebPush);
  const disableWebPush = useAppStore((s) => s.disableWebPush);
  const sendTestWebPush = useAppStore((s) => s.sendTestWebPush);
  const toggleWebPushKind = useAppStore((s) => s.toggleWebPushKind);
  const refreshLnaPermission = useAppStore((s) => s.refreshLnaPermission);
  const showToast = useAppStore((s) => s.showToast);

  const hasRelayHost = hosts.some((h) => Boolean(h.relay?.url));
  const pushSupported = isWebPushSupported();
  const pushDenied =
    typeof Notification !== "undefined" && Notification.permission === "denied";

  const pushKindLabel = (kind: RemotePushKind) => {
    switch (kind) {
      case "approval_needed":
        return t(locale, "pushKindApproval");
      case "question_asked":
        return t(locale, "pushKindQuestion");
      case "artifact_review_needed":
        return t(locale, "pushKindArtifact");
      case "turn_finished":
        return t(locale, "pushKindFinished");
      case "turn_failed":
        return t(locale, "pushKindFailed");
    }
  };

  const [logs, setLogs] = useState(getDiagnosticEntries);

  useEffect(() => {
    void refreshLnaPermission();
    return subscribeDiagnostics(() => setLogs(getDiagnosticEntries()));
  }, [refreshLnaPermission]);

  return (
    <div className="flex flex-col h-full min-h-0 overflow-hidden">
      <div
        className="shrink-0 flex items-center justify-between px-4 pb-3 safe-top-bar panel-top-bar border-b"
        style={{ borderColor: "var(--nmd-rule)" }}
      >
        <h2 className="text-sm font-semibold">{t(locale, "settings")}</h2>
      </div>

      <div className="flex-1 min-h-0 scroll-region p-4 space-y-4">
      {isIosNonStandalone() && (
        <div
          className="flex items-start gap-2.5 rounded-2xl border p-3.5 text-xs leading-relaxed"
          style={{
            background: "var(--nmd-card)",
            borderColor: "var(--nmd-accent)",
            color: "var(--nmd-ink)",
          }}
        >
          <Smartphone className="h-4 w-4 shrink-0 mt-0.5" style={{ color: "var(--nmd-accent)" }} />
          <span>{t(locale, "iosPwaHint")}</span>
        </div>
      )}

      {installEvent && (
        <button
          type="button"
          onClick={() => {
            void installEvent.prompt().finally(onClearInstallEvent);
          }}
          className="w-full flex items-center justify-center gap-2 rounded-2xl py-2.5 px-4 text-xs font-semibold cursor-pointer"
          style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
        >
          <Download className="h-4 w-4" />
          {t(locale, "installPwa")}
        </button>
      )}

      {/* Identity & Security */}
      <section
        className="rounded-2xl border p-4 space-y-3 text-xs"
        style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
      >
        <div className="flex items-center justify-between gap-2">
          <div>
            <div className="font-semibold">{t(locale, "deviceIdentity")}</div>
            <div className="font-mono mt-0.5" style={{ color: "var(--nmd-secondary)" }}>
              {formattedDeviceId || "—"}
            </div>
          </div>
          <button
            type="button"
            onClick={() => {
              void navigator.clipboard.writeText(formattedDeviceId);
              showToast("success", t(locale, "copied"));
            }}
            className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1.5 cursor-pointer"
            style={{ background: "var(--nmd-fill)" }}
          >
            <Copy className="h-3.5 w-3.5" />
            {t(locale, "copy")}
          </button>
        </div>

        <div
          className="border-t pt-3 flex items-center justify-between gap-3"
          style={{ borderColor: "var(--nmd-rule)" }}
        >
          <div>
            <div className="font-semibold flex items-center gap-1.5">
              <Shield className="h-3.5 w-3.5" style={{ color: "var(--nmd-accent)" }} />
              {t(locale, "guestMode")}
            </div>
            <div className="mt-0.5" style={{ color: "var(--nmd-secondary)" }}>
              {t(locale, "guestModeDesc")}
            </div>
          </div>
          <input
            type="checkbox"
            checked={guestMode}
            onChange={(e) => void setGuestMode(e.target.checked)}
            className="h-4 w-4 accent-[var(--nmd-accent)] cursor-pointer"
          />
        </div>
      </section>

      {/* Network & Appearance */}
      <section
        className="rounded-2xl border p-4 space-y-3 text-xs"
        style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
      >
        <div>
          <label className="block font-semibold mb-1.5 flex items-center gap-1.5">
            <Wifi className="h-3.5 w-3.5" style={{ color: "var(--nmd-accent)" }} />
            {t(locale, "networkMode")}
          </label>
          <select
            value={globalNetworkPref}
            onChange={(e) => setGlobalNetworkPref(e.target.value as NetworkPreference)}
            className="w-full rounded-xl p-2.5 border"
            style={{
              background: "var(--nmd-sheet)",
              borderColor: "var(--nmd-rule)",
              color: "var(--nmd-ink)",
            }}
          >
            <option value="auto">{t(locale, "networkAuto")}</option>
            <option value="lan_only">{t(locale, "networkLanOnly")}</option>
            <option value="relay_only">{t(locale, "networkRelayOnly")}</option>
          </select>
        </div>

        <div className="grid grid-cols-2 gap-3">
          <div>
            <label className="block font-semibold mb-1.5">{t(locale, "theme")}</label>
            <select
              value={theme}
              onChange={(e) => setTheme(e.target.value as ThemeMode)}
              className="w-full rounded-xl p-2 border"
              style={{
                background: "var(--nmd-sheet)",
                borderColor: "var(--nmd-rule)",
                color: "var(--nmd-ink)",
              }}
            >
              <option value="system">{t(locale, "themeSystem")}</option>
              <option value="light">{t(locale, "themeLight")}</option>
              <option value="dark">{t(locale, "themeDark")}</option>
            </select>
          </div>

          <div>
            <label className="block font-semibold mb-1.5">{t(locale, "language")}</label>
            <select
              value={locale}
              onChange={(e) => setLocale(e.target.value as Locale)}
              className="w-full rounded-xl p-2 border"
              style={{
                background: "var(--nmd-sheet)",
                borderColor: "var(--nmd-rule)",
                color: "var(--nmd-ink)",
              }}
            >
              <option value="zh-CN">简体中文</option>
              <option value="en">English</option>
            </select>
          </div>
        </div>

        <div className="border-t pt-3 space-y-2.5" style={{ borderColor: "var(--nmd-rule)" }}>
          <div className="flex items-center justify-between gap-3">
            <div>
              <div className="font-semibold flex items-center gap-1.5">
                <Bell className="h-3.5 w-3.5" style={{ color: "var(--nmd-accent)" }} />
                {t(locale, "notifications")}
              </div>
              <div className="mt-0.5" style={{ color: "var(--nmd-secondary)" }}>
                {t(locale, "notificationsDesc")}
              </div>
            </div>
            <div className="flex items-center gap-1.5 shrink-0">
              {webPushEnabled && hasRelayHost && (
                <button
                  type="button"
                  disabled={webPushBusy}
                  onClick={() => void sendTestWebPush()}
                  className="inline-flex items-center gap-1 rounded-xl px-2.5 py-1.5 font-medium cursor-pointer disabled:opacity-45"
                  style={{ background: "var(--nmd-fill)", color: "var(--nmd-ink)" }}
                >
                  {t(locale, "testPush")}
                </button>
              )}
              <button
                type="button"
                disabled={webPushBusy || guestMode || !pushSupported || (!webPushEnabled && !hasRelayHost)}
                onClick={() => void (webPushEnabled ? disableWebPush() : enableWebPush())}
                className="inline-flex items-center gap-1.5 rounded-xl px-3 py-1.5 font-medium cursor-pointer disabled:opacity-45 disabled:cursor-not-allowed"
                style={{
                  background: webPushEnabled ? "var(--nmd-accent)" : "var(--nmd-fill)",
                  color: webPushEnabled ? "var(--nmd-on-accent)" : "var(--nmd-ink)",
                }}
              >
                {webPushBusy && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                {webPushEnabled ? t(locale, "disableNotifications") : t(locale, "enableNotifications")}
              </button>
            </div>
          </div>

          {guestMode && (
            <p className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
              {t(locale, "pushGuestDisabledHint")}
            </p>
          )}
          {!guestMode && isIosNonStandalone() && (
            <p className="text-[11px]" style={{ color: "var(--nmd-attention)" }}>
              {t(locale, "pushIosStandaloneHint")}
            </p>
          )}
          {!guestMode && !isIosNonStandalone() && !hasRelayHost && (
            <p className="text-[11px]" style={{ color: "var(--nmd-secondary)" }}>
              {t(locale, "pushNeedsRelayHint")}
            </p>
          )}
          {pushDenied && (
            <p className="text-[11px]" style={{ color: "var(--nmd-danger)" }}>
              {t(locale, "pushPermissionDeniedHint")}
            </p>
          )}

          {!guestMode && pushSupported && (
            <div className="pt-1">
              <div className="text-[11px] font-medium mb-1.5" style={{ color: "var(--nmd-secondary)" }}>
                {t(locale, "pushKindsTitle")}
              </div>
              <div className="flex flex-wrap gap-1.5">
                {ALL_REMOTE_PUSH_KINDS.map((kind) => {
                  const active = webPushKinds.includes(kind);

                  return (
                    <button
                      key={kind}
                      type="button"
                      onClick={() => void toggleWebPushKind(kind)}
                      className="rounded-lg px-2.5 py-1 text-[11px] font-medium border cursor-pointer"
                      style={{
                        background: active ? "var(--nmd-accent)" : "var(--nmd-sheet)",
                        color: active ? "var(--nmd-on-accent)" : "var(--nmd-secondary)",
                        borderColor: active ? "var(--nmd-accent)" : "var(--nmd-rule)",
                      }}
                    >
                      {pushKindLabel(kind)}
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      </section>

      {/* Capabilities & Connection Diagnostics */}
      <section
        className="rounded-2xl border p-4 space-y-3 text-xs"
        style={{ background: "var(--nmd-card)", borderColor: "var(--nmd-rule)" }}
      >
        <div className="flex items-center justify-between">
          <span className="font-semibold">{t(locale, "diagnostics")}</span>
          <button
            type="button"
            onClick={() => clearDiagnosticEntries()}
            className="inline-flex items-center gap-1 rounded-lg px-2 py-1 cursor-pointer"
            style={{ background: "var(--nmd-fill)" }}
          >
            <Trash2 className="h-3 w-3" />
            {t(locale, "clearLogs")}
          </button>
        </div>

        <div className="grid grid-cols-2 gap-2 text-[11px]">
          <div className="rounded-xl p-2.5" style={{ background: "var(--nmd-sheet)" }}>
            <div style={{ color: "var(--nmd-secondary)" }}>{t(locale, "webTransportCap")}</div>
            <div className="font-semibold mt-0.5">
              {isWebTransportSupported() ? t(locale, "supported") : t(locale, "unsupported")}
            </div>
          </div>
          <div className="rounded-xl p-2.5" style={{ background: "var(--nmd-sheet)" }}>
            <div style={{ color: "var(--nmd-secondary)" }}>{t(locale, "lnaPermCap")}</div>
            <div className="font-semibold mt-0.5 capitalize">{lnaPermission}</div>
          </div>
        </div>

        <div
          className="max-h-56 overflow-y-auto rounded-xl p-2.5 font-mono text-[11px] space-y-1"
          style={{ background: "var(--nmd-code-bg)", color: "var(--nmd-code-text)" }}
        >
          {logs.length === 0 ? (
            <div className="opacity-60">No diagnostic entries yet.</div>
          ) : (
            [...logs].reverse().map((entry) => (
              <div key={entry.id} className="break-words">
                <span className="opacity-50">
                  {new Date(entry.atMs).toLocaleTimeString()}{" "}
                </span>
                <span
                  style={{
                    color:
                      entry.level === "error"
                        ? "#f06e66"
                        : entry.level === "warn"
                          ? "#e08a50"
                          : "#6cc080",
                  }}
                >
                  [{entry.scope}]
                </span>{" "}
                {entry.message}
              </div>
            ))
          )}
        </div>
      </section>
      </div>
    </div>
  );
}
