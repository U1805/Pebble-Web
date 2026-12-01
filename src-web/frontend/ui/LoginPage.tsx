import { useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import Button from "@/components/ui/Button";
import Input from "@/components/ui/Input";
import { loginWeb } from "../runtime/login";

export default function LoginPage({ onSuccess }: { onSuccess: () => void }) {
  const { t } = useTranslation();
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  async function handleSubmit(e: FormEvent) {
    e.preventDefault();
    if (submitting) return;
    setError(null);
    setSubmitting(true);
    try {
      await loginWeb(password);
      onSuccess();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setSubmitting(false);
    }
  }

  return (
    <div className="web-login">
      <form className="web-login__form" onSubmit={handleSubmit} aria-busy={submitting}>
        <h1>Pebble</h1>
        <p className="web-login__description">{t("login.signIn", "Sign in to access your mail")}</p>
        <label className="field__label" htmlFor="pebble-password">
          {t("login.password", "Password")}
        </label>
        <Input
          id="pebble-password"
          type="password"
          size="lg"
          autoComplete="current-password"
          autoFocus
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          placeholder="••••••••"
          invalid={!!error}
          aria-describedby={error ? "web-login-error" : undefined}
        />
        {error && <p id="web-login-error" role="alert" className="field__error">{error}</p>}
        <Button type="submit" variant="primary" size="lg" loading={submitting} disabled={!password}>
          {submitting ? t("login.signingIn", "Signing in…") : t("login.submit", "Sign in")}
        </Button>
      </form>
    </div>
  );
}
