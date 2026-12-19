import { ChevronDown, LogOut, MonitorX, Settings } from "lucide-react";
import { AnimatePresence, motion } from "motion/react";
import { useCallback, useRef, useState } from "react";

import { usePresentation } from "../preferences/PresentationProvider";
import { dayLabel } from "../shared/format";
import { useDismiss } from "../shared/useDismiss";

interface Props {
  account: string;
  selfTest: boolean;
  /** The end of the sign-in kept on this computer, in Unix seconds. */
  signedInUntil: number | null;
  canSignOutEverywhere: boolean;
  onSignOut: () => void;
  onSignOutEverywhere: () => void;
  onOpenSettings: () => void;
}

/** A running download pauses at sign-out and resumes at the next sign-in. */
export function AccountMenu(props: Props) {
  const { account } = props;
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);

  useDismiss(open, root, close);

  return (
    <div className="account-menu" ref={root}>
      <button type="button" className="account-button" aria-expanded={open} aria-haspopup="menu" onClick={() => setOpen((value) => !value)}>
        <span className="avatar small" aria-hidden="true">
          {initialOf(account)}
        </span>
        <span className="account-button-name">{account}</span>
        <ChevronDown size={15} aria-hidden="true" />
      </button>
      <AnimatePresence>
        {open && (
          <motion.div
            className="account-popover"
            role="menu"
            initial={{ opacity: 0, y: -6, scale: 0.98 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: -6, scale: 0.98 }}
            transition={{ duration: 0.14 }}
          >
            <AccountMenuItems {...props} onChoose={close} />
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

function initialOf(account: string): string {
  return account.replace(/^dla-/i, "").charAt(0).toUpperCase() || "D";
}

/** What the open menu holds; `onChoose` closes it before an item acts. */
export function AccountMenuItems({
  account,
  selfTest,
  signedInUntil,
  canSignOutEverywhere,
  onSignOut,
  onSignOutEverywhere,
  onOpenSettings,
  onChoose,
}: Props & { onChoose: () => void }) {
  const { t, locale } = usePresentation();
  const item = (action: () => void) => () => {
    onChoose();
    action();
  };
  return (
    <>
      <div className="account-popover-head">
        <span className="avatar" aria-hidden="true">
          {initialOf(account)}
        </span>
        <div>
          <span className="muted">{t("account.signedInAs")}</span>
          <strong>{account}</strong>
          {signedInUntil !== null && <span className="muted">{t("account.signedInUntil", { date: dayLabel(signedInUntil, locale) })}</span>}
          <span className="muted">{t(selfTest ? "account.folderSelfTest" : "account.folderPrivate")}</span>
        </div>
      </div>
      <button type="button" role="menuitem" className="menu-item" onClick={item(onOpenSettings)}>
        <Settings size={16} aria-hidden="true" />
        {t("settings.open")}
      </button>
      <button type="button" role="menuitem" className="menu-item" onClick={item(onSignOut)}>
        <LogOut size={16} aria-hidden="true" />
        {t("account.signOut")}
      </button>
      {canSignOutEverywhere && (
        <button type="button" role="menuitem" className="menu-item" onClick={item(onSignOutEverywhere)}>
          <MonitorX size={16} aria-hidden="true" />
          {t("account.signOutEverywhere")}
        </button>
      )}
    </>
  );
}
