import type { en } from "./locales/en";

export type Locale = "en" | "zh-CN";

export const LOCALE_STORAGE_KEY = "panel-locale";

/** Recursively widen literal string leaves in `en` to `string` for peer locale dictionaries. */
export type DeepStringRecord<T> = {
  readonly [K in keyof T]: T[K] extends string ? string : DeepStringRecord<T[K]>;
};

export type TranslationSchema = DeepStringRecord<typeof en>;

declare module "i18next" {
  interface CustomTypeOptions {
    defaultNS: "translation";
    resources: {
      translation: TranslationSchema;
    };
  }
}
