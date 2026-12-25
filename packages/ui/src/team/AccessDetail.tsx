import { ShieldCheck } from "lucide-react";
import { Button } from "../components/Button";
import { Badge, Card, EmptyState } from "../components/Feedback";
import { SelectField } from "../components/Field";
import { accessLabels, describeReason, type AccessLevel, type Effect, type PathAccess, type PathChange } from "./access-model";
import { levelIcons, type EntryAccess } from "./AccessTree";

export type AccessChoice = Pick<PathChange, "kind" | "access" | "others">;

const levelHints: Record<AccessLevel, string> = {
  none: "Nom visible, contenu protégé.",
  read: "Consulter sans publier de modification.",
  write: "Consulter et publier des modifications.",
};

/** Where the right of one person on one path comes from, and the form that changes it. */
export function AccessDetail({
  path,
  owner,
  access,
  explained,
  loading,
  blocked,
  custom,
  newRule,
  choice,
  onChoose,
  preparing,
  onPrepare,
}: {
  path: string;
  /** Whose rights, e.g. « Vos droits ». */
  owner: string;
  access: EntryAccess;
  explained: PathAccess | null;
  loading: boolean;
  /** Why the right cannot be changed here. */
  blocked?: string;
  /** The project already has custom rules. */
  custom: boolean;
  /** No rule names this person yet: the other paths need a choice too. */
  newRule: boolean;
  choice: AccessChoice;
  onChoose: (choice: AccessChoice) => void;
  preparing: boolean;
  onPrepare: () => void;
}) {
  if (!path)
    return (
      <Card className="access-detail" aria-live="polite">
        <EmptyState compact icon={<ShieldCheck size={22} />} title="Choisissez un fichier ou un dossier">
          Le détail explique d’où vient le droit : règle explicite, héritage d’un dossier ou refus prioritaire.
        </EmptyState>
      </Card>
    );
  return (
    <Card className="access-detail" aria-live="polite">
      <h2 className="team-section-title access-detail__path">{path}</h2>
      <p className="team-muted">{owner}</p>
      <AccessFacts access={access} explained={explained} loading={loading} />
      <hr className="team-separator" />
      <h3 className="team-section-title">Modifier l’accès</h3>
      {blocked ? (
        <p className="team-muted">{blocked}</p>
      ) : (
        <div className="team-form">
          {custom && <p className="team-muted team-small">Règles personnalisées actives : ce changement les complète.</p>}
          <SelectField label="Portée" value={choice.kind} onChange={(event) => onChoose({ ...choice, kind: event.target.value as AccessChoice["kind"] })}>
            <option value="exact">Ce chemin exact</option>
            <option value="subtree">Ce chemin et tout son contenu</option>
          </SelectField>
          <fieldset className="team-choices team-choices--compact">
            <legend className="layrs-field__label">Accès au contenu</legend>
            {(["none", "read", "write"] as AccessLevel[]).map((level) => (
              <label key={level} className="team-choice">
                <input type="radio" name="path-access" checked={choice.access === level} onChange={() => onChoose({ ...choice, access: level })} />
                <span>
                  <strong>
                    {levelIcons[level]} {accessLabels[level]}
                  </strong>
                  <small>{levelHints[level]}</small>
                </span>
              </label>
            ))}
          </fieldset>
          {newRule && (
            <SelectField
              label="Autres chemins pour cette personne"
              value={choice.others}
              onChange={(event) => onChoose({ ...choice, others: event.target.value as Effect })}
              hint="Une nouvelle règle de fichiers est créée pour cette personne."
            >
              <option value="allow">Conserver l’accès selon son rôle</option>
              <option value="deny">Tout interdire sauf ce chemin</option>
            </SelectField>
          )}
          <Button variant="primary" busy={preparing} busyLabel="Préparation…" onClick={onPrepare}>
            Prévisualiser le changement
          </Button>
        </div>
      )}
    </Card>
  );
}

function AccessFacts({ access, explained, loading }: { access: EntryAccess; explained: PathAccess | null; loading: boolean }) {
  if (!access) return <p className="team-muted">{loading ? "Lecture des règles d’accès…" : "Droits non évalués : les règles n’ont pas pu être lues."}</p>;
  return (
    <dl className="access-facts">
      <dt>Résultat</dt>
      <dd>
        <span className={`access-level access-level--${access.level}`}>
          {levelIcons[access.level]} {accessLabels[access.level]}
        </span>{" "}
        {access.source === "server" ? <Badge tone="success">Confirmé par le serveur</Badge> : <Badge>Calculé depuis les règles</Badge>}
      </dd>
      {explained && (
        <>
          <dt>Lecture</dt>
          <dd>
            {explained.read ? "Autorisée" : "Interdite"}. {describeReason(explained.readReason, "read")}
          </dd>
          <dt>Écriture</dt>
          <dd>
            {explained.write ? "Autorisée" : "Interdite"}. {describeReason(explained.writeReason, "write")}
          </dd>
        </>
      )}
    </dl>
  );
}
