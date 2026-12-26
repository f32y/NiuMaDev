import { Camera, Link2, ShieldAlert, Smartphone, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { t } from "../i18n";
import { useAppStore } from "../state/appStore";
import { ensureWasmReady, isWasmReady, parsePairingUri } from "../wasm/loader";
import { isIosNonStandalone } from "./pwaEnv";

type JsQrFn = typeof import("jsqr").default;

export function isValidPairingUri(raw: string): boolean {
  if (!raw.trim() || !isWasmReady()) return false;
  try {
    parsePairingUri(raw);
    return true;
  } catch {
    return false;
  }
}

export function PairingModal() {
  const open = useAppStore((s) => s.pairingModalOpen);
  const initialUri = useAppStore((s) => s.pendingPairUri);
  const locale = useAppStore((s) => s.locale);
  const lnaPermission = useAppStore((s) => s.lnaPermission);
  const closePairingModal = useAppStore((s) => s.closePairingModal);
  const pairWithUri = useAppStore((s) => s.pairWithUri);
  const showToast = useAppStore((s) => s.showToast);

  const [uriInput, setUriInput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [scanning, setScanning] = useState(false);

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const rafRef = useRef<number | null>(null);
  const jsQrRef = useRef<JsQrFn | null>(null);
  const autoPairedRef = useRef<string | null>(null);

  useEffect(() => {
    if (!open) {
      stopScanner();
      setError(null);
      return;
    }

    if (initialUri) {
      setUriInput(initialUri);

      // On non-standalone iOS Safari, pause before auto-pairing so the user sees the Add-to-Home-Screen
      // guidance (Safari and Home Screen PWAs have isolated IndexedDB storage).
      if (autoPairedRef.current !== initialUri && !isIosNonStandalone()) {
        autoPairedRef.current = initialUri;
        void submitPair(initialUri);
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, initialUri]);

  useEffect(() => () => stopScanner(), []);

  function stopScanner() {
    if (rafRef.current !== null) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = null;
    }

    if (streamRef.current) {
      for (const track of streamRef.current.getTracks()) {
        track.stop();
      }
      streamRef.current = null;
    }

    setScanning(false);
  }

  async function startScanner() {
    setError(null);

    if (!navigator.mediaDevices?.getUserMedia) {
      setError("Camera access is unavailable in this browser context.");
      return;
    }

    try {
      const [, { default: jsQrFn }, stream] = await Promise.all([
        ensureWasmReady(),
        import("jsqr"),
        navigator.mediaDevices.getUserMedia({
          video: { facingMode: "environment" },
          audio: false,
        }),
      ]);

      jsQrRef.current = jsQrFn;
      streamRef.current = stream;
      setScanning(true);

      requestAnimationFrame(() => {
        const video = videoRef.current;
        if (!video) return;
        video.srcObject = stream;
        void video.play().then(() => scanLoop());
      });
    } catch (err) {
      setError(`Camera permission denied or unavailable: ${String(err)}`);
      stopScanner();
    }
  }

  function scanLoop() {
    const video = videoRef.current;
    const canvas = canvasRef.current;
    const decodeQr = jsQrRef.current;

    if (!video || !canvas || !streamRef.current || !decodeQr) return;

    if (video.readyState === video.HAVE_ENOUGH_DATA && video.videoWidth > 0) {
      canvas.width = video.videoWidth;
      canvas.height = video.videoHeight;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });

      if (ctx) {
        ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
        const imageData = ctx.getImageData(0, 0, canvas.width, canvas.height);
        const code = decodeQr(imageData.data, imageData.width, imageData.height);

        if (code?.data && isValidPairingUri(code.data)) {
          stopScanner();
          setUriInput(code.data);
          void submitPair(code.data);
          return;
        }
      }
    }

    rafRef.current = requestAnimationFrame(scanLoop);
  }

  async function submitPair(raw: string) {
    const trimmed = raw.trim();
    if (!trimmed || busy) return;

    setBusy(true);
    setError(null);

    try {
      const rec = await pairWithUri(trimmed);
      setUriInput("");
      showToast("success", `Paired with ${rec.hostName}`);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }

  if (!open) return null;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
      style={{ background: "rgba(0,0,0,0.48)" }}
      onClick={(e) => {
        if (e.target === e.currentTarget && !busy) closePairingModal();
      }}
    >
      <div
        className="w-full max-w-lg rounded-2xl p-5 shadow-2xl border"
        style={{
          background: "var(--nmd-sheet)",
          borderColor: "var(--nmd-rule)",
          color: "var(--nmd-ink)",
        }}
      >
        <div className="flex items-center justify-between mb-3">
          <h2 className="text-base font-semibold">{t(locale, "pairComputer")}</h2>
          <button
            type="button"
            disabled={busy}
            onClick={closePairingModal}
            className="rounded-lg p-1.5 hover:opacity-80 cursor-pointer"
            style={{ background: "var(--nmd-fill)" }}
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <p className="text-xs mb-4" style={{ color: "var(--nmd-secondary)" }}>
          {t(locale, "pairSubtitle")}
        </p>

        {isIosNonStandalone() && (
          <div
            className="mb-3 flex items-start gap-2 rounded-xl p-3 text-xs border"
            style={{
              background: "var(--nmd-card)",
              borderColor: "var(--nmd-rule)",
              color: "var(--nmd-ink2)",
            }}
          >
            <Smartphone className="h-4 w-4 shrink-0 mt-0.5" style={{ color: "var(--nmd-accent)" }} />
            <span>{t(locale, "iosPwaHint")}</span>
          </div>
        )}

        {(lnaPermission === "prompt" || lnaPermission === "denied") && (
          <div
            className="mb-3 flex items-start gap-2 rounded-xl p-3 text-xs border"
            style={{
              background: "var(--nmd-card)",
              borderColor: "var(--nmd-rule)",
              color: lnaPermission === "denied" ? "var(--nmd-danger)" : "var(--nmd-attention)",
            }}
          >
            <ShieldAlert className="h-4 w-4 shrink-0 mt-0.5" />
            <span>
              {lnaPermission === "denied" ? t(locale, "lnaDeniedHint") : t(locale, "lnaPromptHint")}
            </span>
          </div>
        )}

        <div className="mb-4">
          {!scanning ? (
            <button
              type="button"
              onClick={() => void startScanner()}
              className="w-full flex items-center justify-center gap-2 rounded-xl py-2.5 px-4 text-sm font-medium border cursor-pointer hover:opacity-90"
              style={{
                background: "var(--nmd-card)",
                borderColor: "var(--nmd-rule)",
                color: "var(--nmd-ink)",
              }}
            >
              <Camera className="h-4 w-4" style={{ color: "var(--nmd-accent)" }} />
              {t(locale, "scanQr")}
            </button>
          ) : (
            <div className="space-y-2">
              <div className="relative overflow-hidden rounded-xl bg-black aspect-video">
                <video ref={videoRef} playsInline muted className="w-full h-full object-cover" />
                <canvas ref={canvasRef} className="hidden" />
              </div>
              <button
                type="button"
                onClick={stopScanner}
                className="w-full rounded-xl py-2 text-xs font-medium cursor-pointer"
                style={{ background: "var(--nmd-fill)", color: "var(--nmd-ink)" }}
              >
                {t(locale, "stopScan")}
              </button>
            </div>
          )}
        </div>

        <label className="block text-xs font-medium mb-1.5" style={{ color: "var(--nmd-secondary)" }}>
          <span className="inline-flex items-center gap-1.5">
            <Link2 className="h-3.5 w-3.5" />
            {t(locale, "pasteLink")}
          </span>
        </label>

        <textarea
          rows={3}
          value={uriInput}
          onChange={(e) => setUriInput(e.target.value)}
          placeholder={t(locale, "pastePlaceholder")}
          className="w-full rounded-xl p-3 text-xs font-mono border outline-none resize-none"
          style={{
            background: "var(--nmd-card)",
            borderColor: "var(--nmd-rule)",
            color: "var(--nmd-ink)",
          }}
        />

        {error && (
          <p className="mt-2 text-xs break-words" style={{ color: "var(--nmd-danger)" }}>
            {error}
          </p>
        )}

        <div className="mt-4 flex justify-end gap-2">
          <button
            type="button"
            disabled={busy}
            onClick={closePairingModal}
            className="rounded-xl px-4 py-2 text-xs font-medium cursor-pointer"
            style={{ background: "var(--nmd-fill)", color: "var(--nmd-ink)" }}
          >
            {t(locale, "cancel")}
          </button>
          <button
            type="button"
            disabled={busy || !uriInput.trim()}
            onClick={() => void submitPair(uriInput)}
            className="rounded-xl px-4 py-2 text-xs font-semibold cursor-pointer disabled:opacity-50"
            style={{ background: "var(--nmd-accent)", color: "var(--nmd-on-accent)" }}
          >
            {busy ? t(locale, "pairing") : t(locale, "pairNow")}
          </button>
        </div>
      </div>
    </div>
  );
}
