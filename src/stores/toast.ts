// Minimal user-visible notices (no dependency). Actions that used to fail with
// a console.error only push a short message here; each window root (App.vue
// main window / SidebarApp.vue sidebar window) mounts a ToastHost that renders
// it. One notice slot — the newest replaces the older — auto-dismissed.

import { defineStore } from "pinia";
import { errorMessage } from "../lib/errors";

export type ToastKind = "error" | "info";

/** Something to do straight from the notice — "打开" a finished download. */
export interface ToastAction {
  label: string;
  run: () => void;
}

export interface Toast {
  id: number;
  text: string;
  kind: ToastKind;
  action?: ToastAction;
}

/** How long a notice stays up — errors are read, not glanced at. */
export const TOAST_MS = 6000;

let nextId = 1;
/** Auto-dismiss timer of the showing notice. Module level (a timer handle is
 *  not state anyone renders); cleared whenever the notice is replaced or
 *  dismissed. */
let timer = 0;

export const useToastStore = defineStore("toast", {
  state: (): { current: Toast | null } => ({ current: null }),

  actions: {
    show(text: string, kind: ToastKind = "error", action?: ToastAction) {
      // The same message again (a retry failing the same way) only restarts
      // the clock — re-creating the notice would flash it. Its action follows
      // the latest subject (the same file name, downloaded again).
      if (!this.current || this.current.text !== text || this.current.kind !== kind) {
        this.current = { id: nextId++, text, kind, action };
      } else {
        this.current.action = action;
      }
      window.clearTimeout(timer);
      const shown = this.current.id;
      timer = window.setTimeout(() => {
        // Replaced in the meantime — its own timer owns the slot.
        if (this.current?.id === shown) this.current = null;
      }, TOAST_MS);
    },

    /** Show a failure as "<label>：<message>". The error goes through
     *  errorMessage so backend / structured errors read like everywhere else. */
    error(label: string, e: unknown) {
      this.show(`${label}：${errorMessage(e)}`);
    },

    /** Run the showing notice's action, if it has one. The notice comes down
     *  first — the action may raise the next one. */
    runAction() {
      const current = this.current;
      if (!current?.action) return;
      this.dismiss();
      current.action.run();
    },

    dismiss() {
      window.clearTimeout(timer);
      this.current = null;
    },
  },
});
