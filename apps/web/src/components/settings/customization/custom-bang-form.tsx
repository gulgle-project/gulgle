import type { CustomBang } from "gulgle-shared";
import { IconDeviceFloppy, IconPlus } from "@tabler/icons-react";
import { useState } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { useBangManager } from "@/hooks/use-bang-manager.hook";
import { useSettingsSync } from "@/hooks/use-settings-sync.hook";
import { removeLeadingBangs } from "@/utils/bang.utils";

function CustomBangForm({
  bang,
  embedded = false,
  onClose,
  showHeading = true,
}: {
  bang?: CustomBang;
  embedded?: boolean;
  onClose?: () => void;
  showHeading?: boolean;
}) {
  const [trigger, setTrigger] = useState<string>(bang?.t || "");
  const [name, setName] = useState<string>(bang?.s || "");
  const [url, setUrl] = useState<string>(bang?.u || "");
  const fieldIdPrefix = bang ? `edit-bang-${bang.t}` : "add-bang";

  const { addCustomBang, updateCustomBang } = useBangManager();
  const { isAuthenticated, syncToCloud } = useSettingsSync();

  function onSubmitForm(e: React.FormEvent) {
    e.preventDefault();

    if (!trigger || !name || !url) {
      return;
    }

    const newBang: CustomBang = {
      t: removeLeadingBangs(trigger),
      s: name,
      u: url,
      d: new URL(url).hostname,
      c: true,
    };

    if (bang) {
      updateCustomBang(bang.t, newBang);
    } else {
      addCustomBang(newBang);
    }

    setTrigger("");
    setName("");
    setUrl("");
    toast.success(`Bang ${bang ? "updated" : "created"} successfully.`);

    if (isAuthenticated) {
      syncToCloud().catch((error) => console.error("Failed to sync custom bang:", error));
    }

    onClose?.();
  }

  const formContent = (
    <div className="space-y-3">
      {showHeading ? (
        <div>
          <h3 className="text-lg font-semibold">{bang ? "Edit" : "Add"} Custom Bang</h3>
        </div>
      ) : null}
      <div>
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
          <div className="space-y-2">
            <Label className="block" htmlFor={`${fieldIdPrefix}-trigger`}>
              Bang
            </Label>
            <Input
              id={`${fieldIdPrefix}-trigger`}
              onChange={(e) => setTrigger(e.target.value)}
              placeholder="example"
              type="text"
              value={trigger}
            />
          </div>
          <div className="space-y-2">
            <Label className="block" htmlFor={`${fieldIdPrefix}-name`}>
              Name
            </Label>
            <Input
              id={`${fieldIdPrefix}-name`}
              onChange={(e) => setName(e.target.value)}
              placeholder="Example"
              type="text"
              value={name}
            />
          </div>
          <div className="space-y-2 sm:col-span-2">
            <Label className="block" htmlFor={`${fieldIdPrefix}-url`}>
              URL
            </Label>
            <Input
              aria-describedby={`${fieldIdPrefix}-url-help`}
              id={`${fieldIdPrefix}-url`}
              onChange={(e) => setUrl(e.target.value)}
              placeholder="https://example.com/search?q=%s"
              type="text"
              value={url}
            />
            <p className="text-sm text-muted-foreground" id={`${fieldIdPrefix}-url-help`}>
              Use <code>%s</code> or <code>{"{query}"}</code> for the full query, <code>{"{1}"}</code>,{" "}
              <code>{"{2}"}</code> for individual words, and <code>{"{*}"}</code> for the remaining words. Example:{" "}
              <code className="break-all">{"https://github.com/{1}/pull/{2}"}</code>
            </p>
          </div>
          <div className="sm:col-span-2">
            <div className={bang ? "grid grid-cols-2 gap-2" : "grid grid-cols-1"}>
              {bang ? (
                <Button onClick={onClose} type="button" variant="outline">
                  Cancel
                </Button>
              ) : null}
              <Button type="submit">
                {bang ? (
                  <>
                    <IconDeviceFloppy />
                    Save Changes
                  </>
                ) : (
                  <>
                    <IconPlus />
                    Add Bang
                  </>
                )}
              </Button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );

  return (
    <form onSubmit={onSubmitForm}>
      {embedded ? (
        formContent
      ) : (
        <section className="rounded-xl bg-card p-6 text-card-foreground shadow-xs ring-1 ring-foreground/10">
          {formContent}
        </section>
      )}
    </form>
  );
}

export function AddCustomBangForm() {
  return <CustomBangForm />;
}

export function EditCustomBangForm({
  bang,
  embedded,
  onClose,
  showHeading,
}: {
  bang: CustomBang;
  embedded?: boolean;
  onClose: () => void;
  showHeading?: boolean;
}) {
  return <CustomBangForm bang={bang} embedded={embedded} onClose={onClose} showHeading={showHeading} />;
}
