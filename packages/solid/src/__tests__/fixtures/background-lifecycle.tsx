import { dirname, resolve } from "node:path"
import { createSignal, onCleanup } from "solid-js"
import { Button, registerApplicationCommand, render, Text, View } from "@solo/solid"
import type { Root } from "@solo/solid"

const background = process.env.SOLO_BACKGROUND !== "0"
const asksToQuit = process.env.SOLO_QUIT_REQUEST === "1"
let root: Root
const [quitRequests, setQuitRequests] = createSignal(0)
let keepRunning = () => {}
const onQuitRequest = asksToQuit
  ? () => {
      setQuitRequests((count) => count + 1)
      return new Promise<void>((resolve) => { keepRunning = resolve })
    }
  : undefined

function App() {
  const [ticks, setTicks] = createSignal(0)
  const timer = setInterval(() => setTicks((value) => value + 1), 25)
  onCleanup(() => clearInterval(timer))
  // Solo adds the Quit shortcut with the first command.
  registerApplicationCommand({ id: "close", label: "Close", menu: "Window", run: () => close() })
  const close = () => {
    root.closeWindow()
    if (background) {
      setTimeout(() => {
        console.error("background:timer-progressed")
        root.showWindow()
        console.error("background:window-reopened")
      }, 300)
    }
  }
  return <View style={{ display: "flex", gap: 8, padding: 16 }}>
    <Text testId="ticks">Ticks: {ticks()}</Text>
    <Text testId="quit-requests">Quit requests: {quitRequests()}</Text>
    <Button testId="keep-running" onClick={() => keepRunning()}>Keep running</Button>
    <Button testId="close" onClick={close}>Close</Button>
    <Button testId="quit" onClick={() => root.quitApplication()}>Quit</Button>
  </View>
}

root = render(() => <App />, background ? {
  title: "Solo Background",
  onQuitRequest,
  menuBar: {
    iconPath: resolve(dirname(process.execPath), "../Resources/menu.png"),
    tooltip: "Solo Background",
  },
} : { title: "Solo Default Lifecycle", onQuitRequest })
