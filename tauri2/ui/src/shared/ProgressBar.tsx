export type ProgressBarState = "running" | "waiting" | "paused" | "failed" | "done";

/**
 * How far a task has got, drawn alike in every DLA app. While it runs the bar
 * fills with a moving shine; while it waits, or before the amount is known, a
 * sweep runs along it. A paused bar turns grey, a failed one red, and a
 * finished one stays full and still.
 */
export function ProgressBar({
  percent,
  state = "running",
  label,
  valueText,
  className,
}: {
  /** 0 to 100, or null while the amount is not known yet. */
  percent: number | null;
  state?: ProgressBarState;
  /** What the bar measures, for screen readers. Left out, the text beside it says so. */
  label?: string;
  /** How far it got in words, such as "1.2 GB of 3 GB". */
  valueText?: string;
  className?: string;
}) {
  const value = percent === null ? null : Math.min(100, Math.max(0, percent));
  const classes = ["progress-bar", `is-${state}`];
  if (value === null) classes.push("is-unknown");
  if (className) classes.push(className);
  return (
    <div
      className={classes.join(" ")}
      role={label ? "progressbar" : undefined}
      aria-hidden={label ? undefined : true}
      aria-label={label}
      aria-valuemin={label ? 0 : undefined}
      aria-valuemax={label ? 100 : undefined}
      aria-valuenow={label && value !== null ? Math.round(value) : undefined}
      aria-valuetext={label ? valueText : undefined}
    >
      {value === null ? null : <i style={{ width: `${value}%` }} />}
    </div>
  );
}

/** A share of a total as a percent, or null while the total is not known. */
export function percentOf(part: number, total: number): number | null {
  return total > 0 ? (part / total) * 100 : null;
}
