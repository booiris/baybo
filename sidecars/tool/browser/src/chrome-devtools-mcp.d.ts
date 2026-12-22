declare module "chrome-devtools-mcp" {
  export interface CreateMcpServerArgs {
    headless: boolean;
    isolated: boolean;
    usageStatistics: boolean;
    performanceCrux: boolean;
    userDataDir: string;
    executablePath?: string | undefined;
    channel?: string | undefined;
    chromeArg?: string[] | undefined;
    ignoreDefaultChromeArg?: string[] | undefined;
    acceptInsecureCerts?: boolean | undefined;
    proxyServer?: string | undefined;
    viewport?: { width: number; height: number } | undefined;
    redactNetworkHeaders: boolean;
    // Keys are `category<Capitalised ToolCategory value>`; CDDM derives
    // them from the category string at runtime, so a mistyped key is not
    // a type error there — it just never matches and the category keeps
    // its default.
    categoryNavigation: boolean;
    categoryDebugging: boolean;
    categoryEmulation: boolean;
    categoryPerformance: boolean;
    categoryNetwork: boolean;
    categoryExtensions: boolean;
    slim: boolean;
    pageIdRouting: boolean;
    categoryInput: boolean;
    javascriptEvaluation: boolean;
    fileNavigations: boolean;
    filesystemRoot: string[];
    browserUrl?: string;
    experimentalStructuredContent?: boolean | undefined;
  }

  export class ServerConfig {
    constructor(init: { cliArgs: object; fileArgs: object; resolved: CreateMcpServerArgs });
    readonly resolved: CreateMcpServerArgs;
  }

  export class BrowserManager {
    constructor(config: ServerConfig);
  }

  export class McpServer {
    static from(config: ServerConfig, options: { browserManager: BrowserManager }): Promise<McpServer>;
    connect(transport: unknown): Promise<void>;
    close(): Promise<void>;
  }
}
