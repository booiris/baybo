import type { TurnStatusKind, TurnTrace } from '../../types/trace';

const MAX_CONCURRENT = 6;

export interface TurnRequest {
  turnId: string;
  status: TurnStatusKind;
}

export class TurnRequests {
  private readonly pending = new Map<string, TurnRequest>();
  private readonly running = new Map<string, AbortController>();
  private readonly received = new Map<string, TurnTrace>();
  private readonly errors = new Map<string, string>();
  private priority?: string;
  private readonly fetchedStatus = new Map<string, TurnStatusKind>();
  private frame: number | null = null;

  constructor(
    private readonly load: (id: string, signal: AbortSignal) => Promise<TurnTrace | null>,
    private readonly publish: (loading: Set<string>, batch: Map<string, TurnTrace>, errors: Map<string, string>) => void,
  ) {}

  hasStatus(id: string, status: TurnStatusKind) {
    return this.fetchedStatus.get(id) === status;
  }

  hasError(id: string) {
    return this.errors.has(id);
  }

  schedule(requests: TurnRequest[], priority?: string) {
    if (requests.length === 0 && this.pending.size === 0) return;
    this.pending.clear();
    this.priority = undefined;
    for (const request of requests) {
      if (this.running.has(request.turnId)) continue;
      if (this.received.has(request.turnId) && this.hasStatus(request.turnId, request.status)) continue;
      this.errors.delete(request.turnId);
      this.pending.set(request.turnId, request);
    }
    if (priority != null && this.pending.has(priority)) this.priority = priority;
    this.drain();
  }

  retry(request: TurnRequest) {
    this.schedule([...this.pending.values(), request], request.turnId);
  }

  cancel() {
    this.errors.clear();
    this.pending.clear();
    this.priority = undefined;
    this.fetchedStatus.clear();
    for (const controller of this.running.values()) controller.abort();
    this.running.clear();
    this.received.clear();
    if (this.frame != null) cancelAnimationFrame(this.frame);
    this.frame = null;
  }

  private drain() {
    while (this.running.size < MAX_CONCURRENT && this.pending.size > 0) {
      const request = this.priority == null ? this.pending.values().next().value! : this.pending.get(this.priority)!;
      this.priority = undefined;
      this.pending.delete(request.turnId);
      const controller = new AbortController();
      this.running.set(request.turnId, controller);
      void this.run(request, controller.signal);
    }
    if (this.frame == null) {
      this.frame = requestAnimationFrame(() => {
        this.frame = null;
        this.publish(new Set([...this.pending.keys(), ...this.running.keys()]), new Map(this.received), new Map(this.errors));
        this.received.clear();
      });
    }
  }

  private async run({ turnId, status }: TurnRequest, signal: AbortSignal) {
    try {
      const trace = await this.load(turnId, signal);
      if (!trace) throw new Error('Turn details are unavailable.');
      if (!signal.aborted) {
        this.received.set(turnId, trace);
        this.fetchedStatus.set(turnId, status);
      }
    } catch (error) {
      if (!signal.aborted) {
        this.errors.set(turnId, error instanceof Error ? error.message : 'Could not load turn.');
      }
    } finally {
      if (!signal.aborted) {
        this.running.delete(turnId);
        this.drain();
      }
    }
  }
}
