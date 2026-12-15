import { t } from "../i18n";
import { useAppStore } from "../state/appStore";
import type { HostConnectionState } from "../transport/types";

function extractEndpointHost(endpoint: string): string | null {
  try {
    return new URL(endpoint).host || null;
  } catch {
    return null;
  }
}

export function ConnectionBadge({ state }: { state?: HostConnectionState }) {
  const locale = useAppStore((s) => s.locale);
  const st = state ?? { status: "disconnected" };

  let label = t(locale, "statusDisconnected");
  let dotColor = "var(--nmd-offline)";
  let textColor = "var(--nmd-secondary)";

  if (st.status === "online") {
    dotColor = "var(--nmd-online)";
    textColor = "var(--nmd-ink)";

    let pathLabel =
      st.transport === "lan_wt"
        ? t(locale, "pathLanWt")
        : st.transport === "lan_ws"
          ? t(locale, "pathLanWs")
          : st.transport === "lan_wss"
            ? t(locale, "pathLanWss")
            : t(locale, "pathRelay");

    if (st.transport === "relay") {
      const relayHost = extractEndpointHost(st.endpoint);

      if (relayHost) {
        pathLabel = `${pathLabel} (${relayHost})`;
      }
    }

    label = st.rttMs ? `${pathLabel} · ${st.rttMs}ms` : pathLabel;
  } else if (st.status === "connecting" || st.status === "reconnecting") {
    dotColor = "var(--nmd-attention)";
    label = st.status === "connecting" ? t(locale, "statusConnecting") : t(locale, "statusReconnecting");
  } else if (st.status === "offline") {
    dotColor = "var(--nmd-offline)";
    label = t(locale, "statusOffline");
  } else if (st.status === "refused") {
    dotColor = "var(--nmd-danger)";
    textColor = "var(--nmd-danger)";
    label = t(locale, "statusRefused");
  } else if (st.status === "version_mismatch") {
    dotColor = "var(--nmd-danger)";
    textColor = "var(--nmd-danger)";
    label = `${t(locale, "statusVersionMismatch")} (v${st.hostMajor})`;
  } else if (st.status === "unreachable") {
    dotColor = "var(--nmd-danger)";
    textColor = "var(--nmd-danger)";
    label = t(locale, "statusUnreachable");
  }

  return (
    <span
      className="inline-flex items-center gap-1.5 rounded-full px-2.5 py-0.5 text-xs font-medium"
      style={{ background: "var(--nmd-fill)", color: textColor }}
    >
      <span className="h-2 w-2 rounded-full shrink-0" style={{ background: dotColor }} />
      <span className="truncate">{label}</span>
    </span>
  );
}
