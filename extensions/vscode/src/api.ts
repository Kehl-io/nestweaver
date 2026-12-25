import * as http from "http";

class ApiRequestError extends Error {
  constructor(readonly status: number, detail: string) {
    super(`HTTP ${status}: ${detail}`);
  }
}

interface ImpactResult {
  nodes: { uid: string; name: string; file_path: string; start_line: number }[];
}

export class NestWeaverApi {
  constructor(private baseUrl: string) {}

  get<T>(path: string): Promise<T> {
    return new Promise((resolve, reject) => {
      http.get(`${this.baseUrl}${path}`, (res) => {
        let data = "";
        res.on("data", (chunk) => (data += chunk));
        res.on("end", () => {
          const status = res.statusCode ?? 0;
          const success = status >= 200 && status < 300;
          try {
            const body = JSON.parse(data);
            if (success) {
              resolve(body);
            } else {
              const detail = body?.message ?? body?.error;
              reject(new ApiRequestError(status, typeof detail === "string" ? detail : path));
            }
          } catch {
            reject(success ? new Error(`Parse failed: ${path}`) : new ApiRequestError(status, path));
          }
        });
        res.on("error", reject);
      }).on("error", reject);
    });
  }

  health() { return this.get<{ status: string }>("/api/v1/health"); }
  search(q: string, limit = 10) { return this.get<any[]>(`/api/v1/search?q=${encodeURIComponent(q)}&limit=${limit}`); }
  symbol(uid: string) { return this.get<any>(`/api/v1/symbol/${encodeURIComponent(uid)}`); }
  async impact(nameOrUid: string): Promise<ImpactResult> {
    let uid: string | undefined;
    try {
      // Symbol lookup handles exact names and qualification without truncating candidates.
      const detail = await this.symbol(nameOrUid);
      uid = detail?.symbol?.uid;
    } catch (error) {
      if (error instanceof ApiRequestError && error.status === 409) {
        throw new Error(`Ambiguous symbol "${nameOrUid}". Use a file::name or symbol UID.`);
      }
      if (!(error instanceof ApiRequestError && error.status === 404)) {
        throw error;
      }
    }
    if (!uid) {
      throw new Error(`Symbol "${nameOrUid}" not found. Check its spelling and case, or search the indexed workspace.`);
    }
    const result = await this.get<ImpactResult>(`/api/v1/impact/${encodeURIComponent(uid)}`);
    if (!Array.isArray(result?.nodes)) {
      throw new Error("The impact endpoint did not return affected symbols.");
    }
    return { ...result, nodes: result.nodes.filter((node) => node.uid !== uid) };
  }
  context(seeds: string[]) { return this.get<any>(`/api/v1/context?seeds=${seeds.map(encodeURIComponent).join(',')}`); }
  guide(): Promise<string> {
    return this.get<any>("/api/v1/guide").then((r) => (typeof r === "string" ? r : r.content ?? JSON.stringify(r)));
  }
}
