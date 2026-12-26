// Extensión de ejemplo: usa la API de VS Code tal cual; ColabIDE la ejecuta en su host de Node.
const vscode = require('vscode');
const fs = require('fs');
const os = require('os');
const path = require('path');

function activate(context) {
  context.subscriptions.push(vscode.commands.registerCommand('hola.saludar', async () => {
    const saludo = vscode.workspace.getConfiguration('hola').get('saludo', '¿?');
    const files = await vscode.workspace.findFiles('**/*.py');
    const veces = context.globalState.get('veces', 0) + 1;
    await context.globalState.update('veces', veces);

    // Un archivo nuevo y una edición: pasan por ColabIDE (en vivo para la sala).
    const uri = vscode.Uri.joinPath(vscode.workspace.workspaceFolders[0].uri, 'SALUDO.md');
    await vscode.workspace.fs.writeFile(uri, Buffer.from(saludo + ' desde una extensión de VS Code\n'));
    if (files.length) {
      const edit = new vscode.WorkspaceEdit();
      edit.insert(files[0], new vscode.Position(0, 0), '# ' + saludo + ' (extensión)\n');
      await vscode.workspace.applyEdit(edit);
    }

    // Fuera del proyecto no se puede escribir (Landlock).
    let escapo = false;
    try { fs.writeFileSync(path.join(os.homedir(), '.colabide-e2e-vscode'), 'x'); escapo = true; } catch (e) {}

    vscode.window.showInformationMessage(saludo + ': ' + files.length + ' archivo(s) .py, vez ' + veces);
    return { archivos: files.length, veces, escapo };
  }));
  // Desde los menús del editor/explorador y la barra del editor: llega la URI del archivo.
  context.subscriptions.push(vscode.commands.registerCommand('hola.archivo', async (uri) => {
    const p = uri ? (uri.fsPath || uri.path || String(uri)) : '(sin archivo)';
    vscode.window.showInformationMessage('Hola: el archivo es ' + p);
    return p;
  }));
  context.subscriptions.push(vscode.commands.registerCommand('hola.preguntar', async () => {
    const r = await vscode.window.showQuickPick(['uno', 'dos', 'tres'], { placeHolder: 'Elige' });
    return r || null;
  }));
}

module.exports = { activate, deactivate() {} };
