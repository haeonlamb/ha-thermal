// Loading placeholders shaped like the content they replace (no spinners for page loads).
import { Card } from "./ui.tsx";

export function Skel({ w = "100%", h = 14, r }: { w?: string; h?: number; r?: number }) {
  return <span class="skel" style={{ width: w, height: `${h}px`, borderRadius: r != null ? `${r}px` : undefined }} />;
}

function Lines({ n, widths }: { n: number; widths?: string[] }) {
  return (
    <div class="stack" style={{ gap: "10px" }}>
      {Array.from({ length: n }, (_, i) => <Skel key={i} w={widths?.[i % widths.length] ?? "100%"} />)}
    </div>
  );
}

export function RoomGridSkeleton({ n = 3 }: { n?: number }) {
  return (
    <div class="grid grid-rooms" aria-hidden="true">
      {Array.from({ length: n }, (_, i) => (
        <Card key={i}>
          <div class="stack">
            <div class="row">
              <Skel w="40%" h={18} />
              <span class="grow" />
              <Skel w="72px" h={22} r={11} />
            </div>
            <div class="row" style={{ gap: "16px" }}>
              <Skel w="84px" h={44} />
              <Skel w="64px" h={30} />
              <Skel w="64px" h={30} />
            </div>
            <Skel h={44} />
            <Lines n={1} widths={["70%"]} />
          </div>
        </Card>
      ))}
    </div>
  );
}

export function PageSkeleton({ label = "불러오는 중" }: { label?: string }) {
  return (
    <div role="status" aria-label={label}>
      <div class="hero" aria-hidden="true">
        <Card>
          <Lines n={2} widths={["50%", "80%"]} />
        </Card>
        <Card>
          <Lines n={2} widths={["30%", "60%"]} />
        </Card>
      </div>
      <div style={{ height: "24px" }} />
      <RoomGridSkeleton />
    </div>
  );
}

export function ChartSkeleton({ height = 300, label = "그래프 불러오는 중" }: { height?: number; label?: string }) {
  return (
    <div role="status" aria-label={label}>
      <Skel h={height} r={8} />
      <div style={{ height: "10px" }} />
      <Lines n={1} widths={["60%"]} />
    </div>
  );
}

export function CardsSkeleton({ n = 2, lines = 4 }: { n?: number; lines?: number }) {
  return (
    <div class="grid grid-2" role="status" aria-label="불러오는 중">
      {Array.from({ length: n }, (_, i) => (
        <Card key={i}>
          <Lines n={lines} widths={["40%", "90%", "75%", "85%", "60%"]} />
        </Card>
      ))}
    </div>
  );
}

export function ListSkeleton({ n = 8 }: { n?: number }) {
  return (
    <div role="status" aria-label="불러오는 중">
      <Lines n={n} widths={["90%", "70%", "80%", "60%"]} />
    </div>
  );
}
