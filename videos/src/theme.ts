// Posit brand values (from posit-tokens.css in the posit-brand skill).
export const color = {
  white: "#FFFFFF",
  blue: "#447099", // Posit Blue: eyebrows, accents
  blueLight: "#A1B7CB", // muted text on dark
  navy: "#111C26", // dark surface (terminal)
  gray: "#404041", // Posit Gray: headlines
  grayBody: "#717171", // body text on white
  grayLight: "#CFCFCF", // terminal output on navy
  orange: "#EE6331", // big shapes and underlines only, never text
};

export const font = {
  sans: "Open Sans",
  mono: "Source Code Pro",
};

export const W = 1080;
export const H = 1920;
export const FPS = 30;
export const MARGIN = 80;

// Brand motion curve: quiet ease-out, 150-400ms.
export const EASE = [0.16, 1, 0.3, 1] as const;
