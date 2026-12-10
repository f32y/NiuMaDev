import { Image as ImageIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { remoteManager } from "../transport/manager";

export function BlobImage({
  hostId,
  blobId,
  alt = "Attachment",
  className = "max-h-64 rounded-xl border object-contain cursor-zoom-in",
}: {
  hostId: string;
  blobId: string;
  alt?: string;
  className?: string;
}) {
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const [zoomed, setZoomed] = useState(false);

  useEffect(() => {
    let active = true;
    let objectUrl: string | null = null;

    const client = remoteManager.getClient(hostId);
    if (!client) {
      setFailed(true);
      return;
    }

    void client
      .downloadBlob(blobId)
      .then(({ bytes, mediaType }) => {
        if (!active) return;
        const blob = new Blob([bytes as BlobPart], { type: mediaType });
        objectUrl = URL.createObjectURL(blob);
        setUrl(objectUrl);
      })
      .catch(() => {
        if (active) setFailed(true);
      });

    return () => {
      active = false;
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    };
  }, [hostId, blobId]);

  if (failed) {
    return (
      <div
        className="inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-xs border"
        style={{ background: "var(--nmd-fill)", borderColor: "var(--nmd-rule)" }}
      >
        <ImageIcon className="h-3.5 w-3.5" />
        <span className="font-mono">{blobId.slice(0, 10)}</span>
      </div>
    );
  }

  if (!url) {
    return (
      <div
        className="h-24 w-32 rounded-xl animate-pulse"
        style={{ background: "var(--nmd-fill)" }}
      />
    );
  }

  return (
    <>
      <img
        src={url}
        alt={alt}
        className={className}
        style={{ borderColor: "var(--nmd-rule)" }}
        onClick={() => setZoomed(true)}
      />
      {zoomed && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center p-4 cursor-zoom-out"
          style={{ background: "rgba(0,0,0,0.82)" }}
          onClick={() => setZoomed(false)}
        >
          <img src={url} alt={alt} className="max-h-[90vh] max-w-[92vw] rounded-xl object-contain" />
        </div>
      )}
    </>
  );
}
