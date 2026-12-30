import { WorkStatus } from "../../components/WorkStatus";
import { fmtC, fmtElapsed } from "../../lib/format";
import type { SessionRunView } from "./sessionRun";
import type { ExecutionRow } from "./workRows";

/** Past this many rows the finished ones fold away; one that failed or is
 *  still going always shows. */
const OPEN_ROWS = 20;

const figure = (n: number | null, unit: string): string => (n === null ? "" : `${fmtC(n)} ${unit}`);

function Row({ row }: { row: ExecutionRow }) {
  return (
    <div className={`execrow${row.superseded ? " execrow--superseded" : ""}`} data-status={row.state.status}>
      <span className="execrow__name">
        {row.label}
        {row.superseded && <span className="modelrow__tag execrow__tag">run again</span>}
      </span>
      <WorkStatus status={row.state.status} abandonReason={row.state.abandonReason} label={row.word} className="execrow__status" />
      <span className="execrow__figs">
        {[figure(row.turns, row.turns === 1 ? "turn" : "turns"), figure(row.tokens, "tok"), fmtElapsed(row.activeMs)].filter(Boolean).join(" · ")}
      </span>
      {row.error && <span className="execrow__error">{row.error}</span>}
    </div>
  );
}

/** Every execution the page's figures cover, one row each; nothing on a page
 *  of one. */
export function WorkList({ work }: { work: SessionRunView["work"] }) {
  if (!work) return null;
  const { heading, rows } = work;
  const folded = rows.length > OPEN_ROWS ? rows.filter((r) => r.state.status === "complete") : [];
  const shown = rows.filter((r) => !folded.includes(r));
  return (
    <section className="runsec" data-head={heading} aria-label={heading}>
      {shown.length > 0 && (
        <div className="track execs">
          {shown.map((r) => (
            <Row key={r.key} row={r} />
          ))}
        </div>
      )}
      {folded.length > 0 && (
        <details className="disclosure">
          <summary className="disclosure__sum">{folded.length} complete</summary>
          <div className="execs execs--folded">
            {folded.map((r) => (
              <Row key={r.key} row={r} />
            ))}
          </div>
        </details>
      )}
    </section>
  );
}
