interface ImportMetaEnv {
  readonly VITE_API_URL?: string;
  readonly VITE_INDEXER_URL?: string;
  readonly PROD: boolean;
  readonly DEV: boolean;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
