import { Eye, EyeOff } from "lucide-react";
import { useState, type ComponentProps } from "react";

import { usePresentation } from "../preferences/PresentationProvider";

/**
 * A password field with its own show button. WebView2 adds a reveal button of
 * its own on Windows that long passwords run into, so that one is hidden
 * (password-input.css) and every platform gets this one, kept clear of the
 * text.
 */
export function PasswordInput({ className, ...input }: Omit<ComponentProps<"input">, "type">) {
  const { t } = usePresentation();
  const [shown, setShown] = useState(false);
  return (
    <span className={className ? `password-input ${className}` : "password-input"}>
      <input spellCheck={false} autoCapitalize="off" {...input} type={shown ? "text" : "password"} />
      <button
        type="button"
        className="password-reveal"
        aria-label={t("password.show")}
        title={t("password.show")}
        aria-pressed={shown}
        disabled={input.disabled}
        onClick={() => setShown((value) => !value)}
      >
        {shown ? <EyeOff size={16} aria-hidden="true" /> : <Eye size={16} aria-hidden="true" />}
      </button>
    </span>
  );
}
