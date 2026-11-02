import { libraryIpc } from "../ipc/library";
import { useAppStore } from "../state/appStore";

/** Open Windows Explorer with the file selected (falls back to its folder). */
export function revealFileInExplorer(path: string): void {
  void libraryIpc.revealInExplorer(path).catch((err) =>
    useAppStore.getState().showToast(`Couldn't open Explorer: ${err}`, "error"),
  );
}
