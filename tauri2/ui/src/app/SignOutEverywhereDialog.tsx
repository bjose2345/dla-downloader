import { CircleAlert } from "lucide-react";
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState, type KeyboardEvent } from "react";

import type { Notice } from "../backend/types";
import { usePresentation } from "../preferences/PresentationProvider";
import { signInText } from "../shared/copy";

interface Props {
  open: boolean;
  onClose: () => void;
  /** Signs out everywhere; answers why not, or null once done. */
  onConfirm: () => Promise<Notice | null>;
}

/** Asks before ending the account's sessions on every device. */
export function SignOutEverywhereDialog({ open, onClose, onConfirm }: Props) {
  return <AnimatePresence>{open && <ConfirmBox onClose={onClose} onConfirm={onConfirm} />}</AnimatePresence>;
}

export function ConfirmBox({ onClose, onConfirm }: Omit<Props, "open">) {
  const { t } = usePresentation();
  const [pending, setPending] = useState(false);
  const [problem, setProblem] = useState<Notice | null>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const confirm = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    cancel.current?.focus();
    document.documentElement.classList.add("scroll-locked");
    return () => {
      document.documentElement.classList.remove("scroll-locked");
      previous?.focus?.();
    };
  }, []);

  // The buttons were disabled while DLA answered, which took the focus away.
  useEffect(() => {
    if (problem) cancel.current?.focus();
  }, [problem]);

  const leave = () => {
    if (!pending) onClose();
  };

  const keys = (event: KeyboardEvent) => {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      leave();
    } else if (event.key === "Tab") {
      // Focus stays on the two buttons while the question is open.
      const buttons = [cancel.current, confirm.current].filter((button): button is HTMLButtonElement => Boolean(button && !button.disabled));
      if (buttons.length === 0) return;
      const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
      const next = buttons[(at + (event.shiftKey ? buttons.length - 1 : 1)) % buttons.length];
      event.preventDefault();
      next?.focus();
    }
  };

  const signOut = async () => {
    setPending(true);
    setProblem(null);
    try {
      const refused = await onConfirm();
      if (refused) setProblem(refused);
      else onClose();
    } catch (error) {
      setProblem({ code: "server", detail: String(error) });
    } finally {
      setPending(false);
    }
  };

  return (
    <motion.div className="confirm-backdrop" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} onMouseDown={(event) => event.target === event.currentTarget && leave()}>
      <motion.div
        className="confirm-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="sign-out-everywhere-title"
        aria-describedby="sign-out-everywhere-text"
        onKeyDown={keys}
        initial={{ opacity: 0, y: 8, scale: 0.98 }}
        animate={{ opacity: 1, y: 0, scale: 1 }}
        exit={{ opacity: 0, y: 8, scale: 0.98 }}
        transition={{ duration: 0.16 }}
      >
        <h2 id="sign-out-everywhere-title">{t("signOutEverywhere.title")}</h2>
        <p id="sign-out-everywhere-text">{t("signOutEverywhere.text")}</p>
        {problem && (
          <p className="confirm-problem" role="alert">
            <CircleAlert size={16} aria-hidden="true" />
            {signInText(t, problem)}
          </p>
        )}
        <div className="confirm-actions">
          <button ref={cancel} type="button" className="secondary" disabled={pending} onClick={leave}>
            {t("signOutEverywhere.cancel")}
          </button>
          <button ref={confirm} type="button" className="danger" disabled={pending} onClick={() => void signOut()}>
            {pending && <span className="spinner" aria-hidden="true" />}
            {pending ? t("signOutEverywhere.signingOut") : t("signOutEverywhere.confirm")}
          </button>
        </div>
      </motion.div>
    </motion.div>
  );
}
