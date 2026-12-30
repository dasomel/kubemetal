import type { Language } from '../i18n/translations';

/** #419: dates and times are written in the app's language, not the system's. */
export const dateLocale = (language: Language) => (language === 'en' ? 'en-US' : 'ko-KR');
