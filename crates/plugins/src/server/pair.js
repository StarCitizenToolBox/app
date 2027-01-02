// The QR code's secret is in the part of the address that no browser sends.
const secret = location.hash.slice(1)
if (secret) history.replaceState(null, "", "/~/")

const form = document.querySelector("form")
const input = form.querySelector("input")
const button = form.querySelector("button")
const note = form.querySelector(".note")

async function pair(given) {
  button.disabled = true
  note.textContent = ""
  try {
    const headers = { "content-type": "application/json" }
    const answer = await fetch("/~/pair", { method: "POST", headers, body: JSON.stringify(given) })
    if (answer.ok) return void location.replace("/")
    const { problem } = await answer.json()
    note.textContent = form.dataset[problem] || form.dataset.closed
    input.value = ""
  } catch {
    note.textContent = form.dataset.offline
  }
  button.disabled = false
}

form.addEventListener("submit", (event) => {
  event.preventDefault()
  pair({ code: input.value })
})
// It can't be sent before this runs.
button.disabled = false
if (secret) pair({ secret })
