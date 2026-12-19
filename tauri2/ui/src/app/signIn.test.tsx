import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import type { AppInfo, Notice, StartingView } from "../backend/types";
import { AccountMenuItems } from "./AccountMenu";
import { ConfirmBox } from "./SignOutEverywhereDialog";
import { KeptSignIn, WelcomeScreen } from "./WelcomeScreen";

vi.mock("../preferences/PresentationProvider", async () => {
  const { translate } = await import("../i18n/catalogs");
  return {
    usePresentation: () => ({
      locale: "en-US",
      theme: "light",
      resolvedTheme: "light",
      reduceMotion: true,
      setTheme: () => {},
      setLocale: () => {},
      setReduceMotion: () => {},
      t: (key: Parameters<typeof translate>[1], values?: Record<string, string | number>) => translate("en-US", key, values),
    }),
  };
});

const info: AppInfo = { version: "0.1.0", selfTest: false, service: "", lastAccount: null, rememberAccount: false };
const nothing = () => {};

function welcome(props: { starting?: StartingView | null; canStaySignedIn?: boolean; notice?: Notice | null }) {
  return renderToStaticMarkup(
    <WelcomeScreen
      info={info}
      connection={{ archive: { state: "connected" } }}
      notice={props.notice ?? null}
      starting={props.starting ?? null}
      canStaySignedIn={props.canStaySignedIn ?? true}
      onSignIn={() => Promise.resolve()}
      onTryAgain={nothing}
      onOpenSettings={nothing}
      updateReady={false}
    />,
  );
}

const textOf = (html: string) =>
  html
    .replace(/<[^>]+>/g, " ")
    .replace(/&#x27;/g, "'")
    .replace(/&quot;/g, '"')
    .replace(/&amp;/g, "&")
    .replace(/\s+/g, " ");

describe("the Welcome form", () => {
  it("offers to stay signed in, not ticked, between the password and Forgot password", () => {
    const html = welcome({});
    const box = html.match(/<input type="checkbox"[^>]*>/)?.[0] ?? "";
    expect(box).not.toBe("");
    expect(box).not.toContain("checked");
    const text = textOf(html);
    expect(text).toContain("Stay signed in for 2 weeks");
    expect(html.indexOf('id="password"')).toBeLessThan(html.indexOf('type="checkbox"'));
    expect(html.indexOf('type="checkbox"')).toBeLessThan(html.indexOf("Forgot password?"));
  });

  it("hides the box when nothing can be kept", () => {
    const html = welcome({ canStaySignedIn: false });
    expect(html).not.toContain('type="checkbox"');
    expect(textOf(html)).not.toContain("Stay signed in");
    expect(textOf(html)).toContain("Forgot password?");
  });

  it("says a kept sign-in ended above an empty form", () => {
    const html = welcome({ notice: { code: "sign_in_ended" } });
    expect(html).toContain('id="password"');
    expect(textOf(html)).toContain("Your sign-in has ended. Sign in again.");
  });
});

describe("a kept sign-in at start", () => {
  it("shows no form while it is used", () => {
    const html = welcome({ starting: "signing_in" });
    expect(html).not.toContain('id="password"');
    expect(html).not.toContain('type="checkbox"');
    const text = textOf(html);
    expect(text).toContain("Signing in…");
    expect(text).toContain("Use your password");
  });

  it("keeps the screen empty for the first second while the password store is read, then offers the password", () => {
    const html = renderToStaticMarkup(<KeptSignIn starting="reading" onTryAgain={nothing} onUsePassword={nothing} />);
    expect(html).toMatch(/^<div class="kept-sign-in kept-reading" aria-live="polite" aria-busy="true">/);
    expect(textOf(html)).toContain("Signing in…");
    expect(textOf(html)).toContain("Use your password");
    const signingIn = renderToStaticMarkup(<KeptSignIn starting="signing_in" onTryAgain={nothing} onUsePassword={nothing} />);
    expect(signingIn).not.toContain("kept-reading");
    expect(signingIn).not.toContain("aria-busy");
  });

  it("says in one line when DLA can't be reached or refuses the account, and offers to try again", () => {
    const unreachable = textOf(renderToStaticMarkup(<KeptSignIn starting="unreachable" onTryAgain={nothing} onUsePassword={nothing} />));
    expect(unreachable).toContain("Can't reach DLA right now.");
    expect(unreachable).toContain("Try again");
    expect(unreachable).toContain("Use your password");
    const refused = textOf(renderToStaticMarkup(<KeptSignIn starting="refused" onTryAgain={nothing} onUsePassword={nothing} />));
    expect(refused).toContain("Your account can't sign in right now.");
    expect(refused).toContain("Try again");
    expect(refused).not.toContain("Signing in");
  });
});

describe("the account menu", () => {
  const menu = (signedInUntil: number | null, canSignOutEverywhere: boolean) =>
    renderToStaticMarkup(
      <AccountMenuItems
        account="demo-a"
        selfTest={false}
        signedInUntil={signedInUntil}
        canSignOutEverywhere={canSignOutEverywhere}
        onSignOut={nothing}
        onSignOutEverywhere={nothing}
        onOpenSettings={nothing}
        onChoose={nothing}
      />,
    );

  it("says until when the sign-in is kept, then Settings, Sign out and Sign out of all devices", () => {
    const until = Date.UTC(2026, 11, 30, 12) / 1000;
    const text = textOf(menu(until, true));
    expect(text).toContain(`Signed in until ${new Date(until * 1000).toLocaleDateString("en-US", { day: "numeric", month: "short" })}`);
    const order = ["demo-a", "Signed in until", "Settings", "Sign out", "Sign out of all devices"].map((label) => text.indexOf(label));
    expect(order.every((at) => at >= 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);
  });

  it("leaves both out on a receiver without sign-in sessions", () => {
    const text = textOf(menu(null, false));
    expect(text).not.toContain("Signed in until");
    expect(text).not.toContain("all devices");
    expect(text).toContain("Sign out");
  });
});

describe("the sign-out-everywhere question", () => {
  it("asks with the owner's words, Cancel first", () => {
    const html = renderToStaticMarkup(<ConfirmBox onClose={nothing} onConfirm={() => Promise.resolve(null)} />);
    expect(html).toContain('role="alertdialog"');
    expect(html).toContain('aria-modal="true"');
    const text = textOf(html);
    expect(text).toContain("Sign out of all devices?");
    expect(text).toContain("DLA Launcher, DLA Downloader and DLA Collab will ask for your password again.");
    expect(text.indexOf("Cancel")).toBeLessThan(text.indexOf("Sign out everywhere"));
  });
});
