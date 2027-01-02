// The QR code's secret is in the part of the address that no browser sends; from
// here it goes on to where the connection is encrypted.
if (location.hash) document.querySelector(".go").href += "~/" + location.hash
