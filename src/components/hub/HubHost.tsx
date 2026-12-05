import { useEffect } from "react";
import { useAppStore } from "../../state/appStore";
import { useHubStore, parseDeepLink } from "../../state/hubStore";
import { hubIpc } from "../../ipc/hub";
import { FindOnHubModal } from "./FindOnHubModal";
import { UploadToHubModal } from "./UploadToHubModal";
import { OpenFromHubDialog } from "./OpenFromHubDialog";

function handleDeepLink(url: string) {
  console.log(`[fvp:hub] deep link: ${url}`);
  const id = parseDeepLink(url);
  if (id === null) {
    useAppStore.getState().showToast("FVP doesn’t recognise that FVP Hub link.", "warn", 6000);
    return;
  }
  useHubStore.getState().openDeepLink(id);
}

/** Mounts the FVP Hub dialogs and routes `fvp://` links to them. */
export function HubHost() {
  const findOpen = useHubStore((s) => s.findOpen);
  const uploadOpen = useHubStore((s) => s.uploadOpen);
  const deepLinkId = useHubStore((s) => s.deepLinkId);
  const refreshAccount = useHubStore((s) => s.refreshAccount);

  useEffect(() => {
    void refreshAccount();
    // A link FVP was started with (first launch).
    void hubIpc
      .takePendingDeepLink()
      .then((url) => {
        if (url) handleDeepLink(url);
      })
      .catch(() => {});
    // A link clicked while FVP is running (forwarded by single-instance).
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void import("@tauri-apps/api/event").then(({ listen }) =>
      listen<string>("deep-link-open", (e) => {
        if (e.payload) handleDeepLink(e.payload);
      }).then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      }),
    );
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [refreshAccount]);

  return (
    <>
      {findOpen && <FindOnHubModal />}
      {uploadOpen && <UploadToHubModal />}
      {deepLinkId !== null && <OpenFromHubDialog key={deepLinkId} id={deepLinkId} />}
    </>
  );
}
