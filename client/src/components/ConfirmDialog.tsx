// 关闭控制台 / 切换为被控端 / 覆盖已有日志目录之前的确认。
import { useEffect, useState } from "react";
import { quit } from "../lib/actions";
import { api } from "../lib/api";
import { useT } from "../lib/i18n";
import { store, useStore } from "../lib/store";
import { IconPower, IconWarn } from "./Icons";

export function ConfirmDialog() {
  const t = useT();
  const c = useStore((s) => s.confirm);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    setBusy(false);
  }, [c]);

  useEffect(() => {
    if (!c) return;
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !busy) store.setConfirm(null);
    };
    window.addEventListener("keydown", esc);
    return () => window.removeEventListener("keydown", esc);
  }, [c, busy]);

  if (!c) return null;
  const cancel = () => {
    if (!busy) store.setConfirm(null);
  };

  const overwrite = async () => {
    if (c.kind !== "overwriteLogs" || busy) return;
    setBusy(true);
    try {
      const res = await api.exportLogsTo(c.destParent);
      store.setConfirm(null);
      if (res.status === "exported") store.showToast({ kind: "exportedLogs", path: res.path });
      else if (res.status === "empty") store.showToast({ kind: "emptyLogs" });
      else if (res.status === "sameDir") store.showToast({ kind: "sameDirLogs" });
    } catch (e) {
      store.setConfirm(null);
      store.showToast({ kind: "error", error: e });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className="modal-backdrop"
      data-tauri-drag-region="false"
      onPointerDown={(e) => e.target === e.currentTarget && cancel()}
    >
      <div className="modal" role="alertdialog" aria-modal="true" aria-labelledby="confirm-title">
        <div className="modal-icon">{c.kind === "overwriteLogs" ? <IconWarn size={20} /> : <IconPower size={20} />}</div>
        <h3 id="confirm-title">{t(`confirm.${c.kind}.title`)}</h3>
        <p>{c.kind === "overwriteLogs" ? t("confirm.overwriteLogs.body") : t(`confirm.${c.kind}.body`, { n: c.sessions })}</p>
        {c.kind === "overwriteLogs" && <div className="am-path modal-path">{c.destDir}</div>}
        <div className="modal-actions">
          {/* 覆盖确认默认焦点留在取消，关闭/切换模式默认焦点留在确认 */}
          <button className="ghost-btn" autoFocus={c.kind === "overwriteLogs"} disabled={busy} onClick={cancel}>
            {t("confirm.cancel")}
          </button>
          <button
            className="danger-btn"
            autoFocus={c.kind !== "overwriteLogs"}
            disabled={busy}
            onClick={() => void (c.kind === "overwriteLogs" ? overwrite() : quit(c.kind))}
          >
            {busy ? t("menu.exportingLogs") : t(`confirm.${c.kind}.ok`)}
          </button>
        </div>
      </div>
    </div>
  );
}
