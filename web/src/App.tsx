import { Download, Inbox, Monitor, RefreshCw, Settings, Share, X } from "lucide-react";
import { useEffect, useState } from "react";
import { registerSW } from "virtual:pwa-register";
import { ChatView } from "./components/ChatView";
import { FeedPanel } from "./components/FeedPanel";
import { HostPanel } from "./components/HostPanel";
import { InspectorModals } from "./components/InspectorModals";
import { PairingModal } from "./components/PairingModal";
import { SettingsPanel } from "./components/SettingsPanel";
import { isIosNonStandalone, isStandalonePwa } from "./components/pwaEnv";
import { t } from "./i18n";
import { type MainTab, useAppStore } from "./state/appStore";

interface BeforeInstallPromptEvent extends Event {
  prompt(): Promise<void>;
}

let updateSwCallback: ((reloadPage?: boolean) => Promise<void>) | null = null;

export function App() {
  const locale = useAppStore((s) => s.locale);
  const activeTab = useAppStore((s) => s.activeTab);
  const selectedChat = useAppStore((s) => s.selectedChat);
  const pwaUpdatePending = useAppStore((s) => s.pwaUpdatePending);
  const toast = useAppStore((s) => s.toast);
  const bootstrap = useAppStore((s) => s.bootstrap);
  const setActiveTab = useAppStore((s) => s.setActiveTab);
  const closeSelectedChat = useAppStore((s) => s.closeSelectedChat);
  const setPwaUpdatePending = useAppStore((s) => s.setPwaUpdatePending);
  const clearToast = useAppStore((s) => s.clearToast);

  const [installEvent, setInstallEvent] = useState<BeforeInstallPromptEvent | null>(null);
  const [installBannerDismissed, setInstallBannerDismissed] = useState<boolean>(() => {
    try {
      return sessionStorage.getItem("nmd:install-banner-dismissed") === "1";
    } catch {
      return false;
    }
  });

  const showIosInstallBanner = !installBannerDismissed && isIosNonStandalone();
  const showPromptInstallBanner =
    !installBannerDismissed && !showIosInstallBanner && !isStandalonePwa() && Boolean(installEvent);
  const hasTopBanner = pwaUpdatePending || showIosInstallBanner || showPromptInstallBanner;

  function dismissInstallBanner() {
    setInstallBannerDismissed(true);
    try {
      sessionStorage.setItem("nmd:install-banner-dismissed", "1");
    } catch {
      // Ignore storage failure in private browsing.
    }
  }

  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const initialTab = params.get("tab");
    if (initialTab === "feed" || initialTab === "hosts" || initialTab === "settings") {
      setActiveTab(initialTab);
    }
    void bootstrap();

    // Register PWA Service Worker in prompt mode so streaming chats are never disrupted mid-turn.
    updateSwCallback = registerSW({
      immediate: true,
      onNeedRefresh() {
        setPwaUpdatePending(true);
      },
    });

    const onBeforeInstall = (ev: Event) => {
      ev.preventDefault();
      setInstallEvent(ev as BeforeInstallPromptEvent);
    };

    window.addEventListener("beforeinstallprompt", onBeforeInstall);

    // Sync root height/offset with visualViewport so iOS keyboard & standalone PWA never scroll the outer page.
    const syncViewport = () => {
      const vv = window.visualViewport;
      const root = document.documentElement;
      if (vv) {
        root.style.setProperty("--nmd-vh", `${Math.round(vv.height)}px`);
        root.style.setProperty("--nmd-vtop", `${Math.round(vv.offsetTop)}px`);
      } else {
        root.style.setProperty("--nmd-vh", `${window.innerHeight}px`);
        root.style.setProperty("--nmd-vtop", "0px");
      }
      if (window.scrollY !== 0 || window.scrollX !== 0) {
        window.scrollTo(0, 0);
      }
    };

    syncViewport();
    window.addEventListener("resize", syncViewport);
    window.visualViewport?.addEventListener("resize", syncViewport);
    window.visualViewport?.addEventListener("scroll", syncViewport);

    return () => {
      window.removeEventListener("beforeinstallprompt", onBeforeInstall);
      window.removeEventListener("resize", syncViewport);
      window.visualViewport?.removeEventListener("resize", syncViewport);
      window.visualViewport?.removeEventListener("scroll", syncViewport);
    };
  }, [bootstrap, setActiveTab, setPwaUpdatePending]);

  useEffect(() => {
    try {
      const url = new URL(window.location.href);
      if (activeTab === "feed") {
        url.searchParams.delete("tab");
      } else {
        url.searchParams.set("tab", activeTab);
      }
      const next = `${url.pathname}${url.search}${url.hash}`;
      const current = `${window.location.pathname}${window.location.search}${window.location.hash}`;
      if (next !== current) {
        window.history.replaceState(null, "", next);
      }
    } catch {
      // Ignore History API errors in restricted webviews.
    }
  }, [activeTab]);

  const navItems: Array<{ id: MainTab; label: string; icon: typeof Inbox }> = [
    { id: "feed", label: t(locale, "feed"), icon: Inbox },
    { id: "hosts", label: t(locale, "hosts"), icon: Monitor },
    { id: "settings", label: t(locale, "settings"), icon: Settings },
  ];

  const sidebarContent =
    activeTab === "feed" ? (
      <FeedPanel />
    ) : activeTab === "hosts" ? (
      <HostPanel />
    ) : (
      <SettingsPanel
        installEvent={installEvent}
        onClearInstallEvent={() => setInstallEvent(null)}
      />
    );

  return (
    <div
      data-has-top-banner={hasTopBanner ? "true" : "false"}
      className="h-full w-full flex flex-col overflow-hidden"
    >
      {/* Non-intrusive PWA update toast */}
      {pwaUpdatePending && (
        <div
          className="shrink-0 px-4 pb-2 safe-top-bar text-xs flex items-center justify-between gap-2 border-b"
          style={{
            background: "var(--nmd-accent)",
            color: "var(--nmd-on-accent)",
            borderColor: "var(--nmd-rule)",
          }}
        >
          <span>{t(locale, "pwaUpdateReady")}</span>
          <button
            type="button"
            onClick={() => void updateSwCallback?.(true)}
            className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 font-semibold cursor-pointer"
            style={{ background: "rgba(0,0,0,0.22)" }}
          >
            <RefreshCw className="h-3 w-3" />
            {t(locale, "reloadNow")}
          </button>
        </div>
      )}

      {/* Prominent Add-to-Home-Screen / PWA Install Guidance Banner */}
      {showIosInstallBanner && (
        <div
          className={`shrink-0 px-3.5 pb-2.5 ${pwaUpdatePending ? "pt-2.5" : "safe-top-bar"} text-xs flex items-start justify-between gap-2.5 border-b`}
          style={{
            background: "var(--nmd-card)",
            color: "var(--nmd-ink)",
            borderColor: "var(--nmd-rule)",
          }}
        >
          <div className="flex items-start gap-2 min-w-0">
            <Share className="h-4 w-4 shrink-0 mt-0.5" style={{ color: "var(--nmd-accent)" }} />
            <div className="min-w-0 leading-snug">
              <div className="font-semibold">{t(locale, "iosBannerTitle")}</div>
              <div className="text-[11px] mt-0.5" style={{ color: "var(--nmd-secondary)" }}>
                {t(locale, "iosBannerSteps")}
              </div>
            </div>
          </div>
          <button
            type="button"
            onClick={dismissInstallBanner}
            aria-label={t(locale, "dismiss")}
            className="shrink-0 rounded-lg p-1 cursor-pointer hover:opacity-80"
            style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {showPromptInstallBanner && installEvent && (
        <div
          className={`shrink-0 px-3.5 pb-2.5 ${pwaUpdatePending ? "pt-2.5" : "safe-top-bar"} text-xs flex items-center justify-between gap-2 border-b`}
          style={{
            background: "var(--nmd-card)",
            color: "var(--nmd-ink)",
            borderColor: "var(--nmd-rule)",
          }}
        >
          <span className="truncate">{t(locale, "installBannerText")}</span>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              onClick={() => {
                void installEvent.prompt().finally(() => {
                  setInstallEvent(null);
                  dismissInstallBanner();
                });
              }}
              className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 font-semibold cursor-pointer"
              style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
            >
              <Download className="h-3 w-3" />
              {t(locale, "installNow")}
            </button>
            <button
              type="button"
              onClick={dismissInstallBanner}
              aria-label={t(locale, "dismiss")}
              className="rounded-lg p-1 cursor-pointer hover:opacity-80"
              style={{ background: "var(--nmd-fill)", color: "var(--nmd-secondary)" }}
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        </div>
      )}

      {/* Main Responsive Shell */}
      <div className="flex-1 flex min-h-0 overflow-hidden">
        {/* Left Navigation + Panel (always visible on md+, hidden on mobile when a chat is open) */}
        <aside
          className={`${selectedChat ? "hidden md:flex" : "flex"} w-full md:w-88 lg:w-96 shrink-0 flex-col border-r min-h-0 overflow-hidden`}
          style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
        >
          {/* Desktop Top Switcher */}
          <div
            className="hidden md:flex items-center gap-1 p-2 border-b"
            style={{ borderColor: "var(--nmd-rule)" }}
          >
            {navItems.map((item) => {
              const Icon = item.icon;
              const active = activeTab === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setActiveTab(item.id)}
                  className="flex-1 inline-flex items-center justify-center gap-1.5 rounded-xl py-2 text-xs font-medium cursor-pointer transition-colors"
                  style={{
                    background: active ? "var(--nmd-bubble)" : "transparent",
                    color: active ? "var(--nmd-ink)" : "var(--nmd-secondary)",
                  }}
                >
                  <Icon className="h-3.5 w-3.5" />
                  {item.label}
                </button>
              );
            })}
          </div>

          <div className="flex-1 min-h-0 overflow-hidden">{sidebarContent}</div>

          {/* Mobile Bottom Tab Bar */}
          <nav
            className="md:hidden shrink-0 flex items-center border-t safe-bottom-nav"
            style={{ background: "var(--nmd-sheet)", borderColor: "var(--nmd-rule)" }}
          >
            {navItems.map((item) => {
              const Icon = item.icon;
              const active = activeTab === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setActiveTab(item.id)}
                  className="flex-1 flex flex-col items-center gap-0.5 pt-2 pb-1 text-[11px] font-medium cursor-pointer"
                  style={{ color: active ? "var(--nmd-accent)" : "var(--nmd-secondary)" }}
                >
                  <Icon className="h-4 w-4" />
                  {item.label}
                </button>
              );
            })}
          </nav>
        </aside>

        {/* Right Chat Workspace */}
        <main
          className={`${selectedChat ? "flex" : "hidden md:flex"} flex-1 min-w-0 min-h-0 flex-col overflow-hidden`}
        >
          <ChatView onBackMobile={() => closeSelectedChat()} />
        </main>
      </div>

      <PairingModal />
      <InspectorModals />

      {toast && (
        <div
          onClick={clearToast}
          className="fixed bottom-16 md:bottom-5 right-5 z-50 rounded-xl px-4 py-2.5 text-xs font-medium shadow-xl border cursor-pointer max-w-sm"
          style={{
            background: "var(--nmd-card)",
            borderColor:
              toast.tone === "error"
                ? "var(--nmd-danger)"
                : toast.tone === "success"
                  ? "var(--nmd-online)"
                  : "var(--nmd-rule)",
            color: toast.tone === "error" ? "var(--nmd-danger)" : "var(--nmd-ink)",
          }}
        >
          {toast.text}
        </div>
      )}
    </div>
  );
}
