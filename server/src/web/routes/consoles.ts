import type { FastifyInstance } from "fastify";
import { CONSOLES, forgetConsole, savedConsoles } from "../consoles.js";
import { requireAuth } from "../session.js";
import { streamUser } from "../streamUser.js";

/** Settings > Linked accounts: your own Xbox and PlayStation sign-ins on the
 * PC (consoles.ts). Only ever the signed-in person's. */
export async function registerConsoleRoutes(app: FastifyInstance) {
  app.get("/api/consoles", { preHandler: requireAuth }, async (request, reply) => {
    const user = await streamUser(request);
    if (!user) return reply.code(401).send({ error: "unauthorized" });
    return { consoles: savedConsoles(user.id) };
  });

  app.delete<{ Params: { id: string } }>("/api/consoles/:id", { preHandler: requireAuth }, async (request, reply) => {
    const user = await streamUser(request);
    if (!user) return reply.code(401).send({ error: "unauthorized" });
    const known = CONSOLES.find((c) => c.id === request.params.id);
    if (!known) return reply.code(404).send({ error: "No such console" });
    try {
      const result = forgetConsole(user.id, known.id);
      if ("error" in result) return reply.code(409).send(result);
      request.log.info({ player: user.name, console: known.id }, "signed out of a console");
      return result;
    } catch (err) {
      return reply.code(500).send({ error: `Couldn't remove it: ${(err as Error).message}` });
    }
  });
}
