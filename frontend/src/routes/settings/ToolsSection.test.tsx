import { fireEvent, render } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import { describe, expect, it, vi } from "vitest";
import ToolsSection from "./ToolsSection";
import McpServerForm from "./McpServerForm";
import { deleteMcpServer, listMcpServers, updateMcpServer } from "../../api/client";

vi.mock("../../api/client", async () => {
  const actual = await vi.importActual<typeof import("../../api/client")>("../../api/client");
  return {
    ...actual,
    updateMcpServer: vi.fn(),
    deleteMcpServer: vi.fn(),
    listMcpServers: vi.fn(async () => {
      throw new Error("the MCP registry is unreachable");
    }),
    listSkills: vi.fn(async () => {
      throw new Error("the skill store is unreachable");
    }),
  };
});

describe("ToolsSection", () => {
  it("keeps launch details out of the registry list and names the removal target", async () => {
    vi.mocked(listMcpServers).mockResolvedValueOnce([{
      id: "server-1", name: "example", enabled: true, updated_at_unix: 1,
      config: { transport: "http", url: "https://example.org/?key=private-value", headers: [] },
    }]);
    const history = createMemoryHistory();
    history.set({ value: "/settings/tools", replace: true, scroll: false });
    const mount = render(() => (
      <MemoryRouter history={history}>
        <Route path="/settings/tools" component={ToolsSection} />
      </MemoryRouter>
    ));
    await mount.findByText("HTTP endpoint");
    expect(mount.queryByText(/private-value/)).toBeNull();
    fireEvent.click(mount.getByText("Remove"));
    expect(deleteMcpServer).not.toHaveBeenCalled();
    fireEvent.click(mount.getByText("Cancel"));
    expect(mount.queryByText("Confirm removal of example")).toBeNull();
    fireEvent.click(mount.getByText("Remove"));
    fireEvent.click(mount.getByText("Confirm removal of example"));
    expect(deleteMcpServer).toHaveBeenCalledWith("server-1");
  });

  it("keeps each process argument and its environment intact when renaming a server", async () => {
    const config = { transport: "stdio" as const, command: "server", args: ["a b", "", "c"], env: [{ key: "ENV", value: "private" }] };
    const server = { id: "server-1", name: "original", enabled: false, updated_at_unix: 1, config };
    const mount = render(() => <McpServerForm server={server} onCancel={vi.fn()} onSaved={vi.fn()} />);
    expect(mount.getByLabelText("Argument 1")).toHaveValue("a b");
    fireEvent.input(mount.getByLabelText("Name"), { target: { value: "renamed" } });
    fireEvent.click(mount.getByText("Save changes"));
    expect(updateMcpServer).toHaveBeenCalledWith(server.id, { name: "renamed", enabled: false, config });
  });

  it("asks for a server in a dialog rather than growing the page", async () => {
    // A form with a transport, a command line and a set of headers used to
    // expand out of the row the user clicked, moving every row below it.
    const history = createMemoryHistory();
    history.set({ value: "/settings/tools", replace: true, scroll: false });
    const { findByRole, getByRole } = render(() => (
      <MemoryRouter history={history}>
        <Route path="/settings/tools" component={ToolsSection} />
      </MemoryRouter>
    ));

    (await findByRole("button", { name: "Add server" })).click();
    const dialog = getByRole("dialog", { name: "Add MCP server" });
    expect(dialog).toBeInTheDocument();
    // The platform's own modal, so the page behind it is inert and Escape
    // closes it without a listener of ours.
    expect((dialog as HTMLDialogElement).open).toBe(true);
  });

  it("keeps both blocks on screen and says why when their lists fail to load", async () => {
    // Inside a router: the section links to the catalog picker.
    const history = createMemoryHistory();
    history.set({ value: "/settings/tools", replace: true, scroll: false });
    const { findByText, getByRole } = render(() => (
      <MemoryRouter history={history}>
        <Route path="/settings/tools" component={ToolsSection} />
      </MemoryRouter>
    ));

    // A rejected resource must not unmount the block: the reason is shown
    // and the way to add something is still there.
    expect(await findByText("the MCP registry is unreachable")).toBeInTheDocument();
    expect(getByRole("button", { name: "Add server" })).toBeInTheDocument();
    expect(await findByText("the skill store is unreachable")).toBeInTheDocument();
    expect(getByRole("link", { name: /Add from a marketplace/ })).toBeInTheDocument();
  });
});
